//! Voice recording sidecar for discord-history-mcp.
//!
//! The Python service owns the Discord Gateway session and the bot's voice state.
//! It passes voice-server credentials to this process on stdin; this process joins
//! with Songbird's driver (including DAVE end-to-end encryption), streams audio to
//! disk and replies on stdout. Logs go to stderr. Closing stdin, SIGINT or SIGTERM
//! finalises every recording before exit.
mod protocol;
mod recording;

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use anyhow::{bail, ensure, Context as _, Result};
use protocol::{clean_reason, Command, Request, Voice, PROTOCOL};
use recording::{DisconnectHook, Recording, Summary};
use serde_json::{json, Value};
use songbird::{
    driver::{DecodeConfig, DecodeMode},
    Config, CoreEvent, Driver,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Stdout},
    sync::mpsc,
};

/// Songbird retries internally; give up on a join before the caller's own timeout.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(25);
/// Requests are small; reject anything that is not a protocol message.
const MAX_LINE: usize = 16 * 1024;
/// Replied with `"code": "not_recording"` so the caller can tell "already finalised"
/// (for example by a simultaneous disconnect) apart from a failure.
const NOT_RECORDING: &str = "this server is not being recorded";
/// Discord closes the old voice connection (4014) when it moves a call to another
/// voice server, and the new server arrives separately through the gateway. Keep
/// the recording open this long for those credentials before finalising it.
const RECOVERY_WINDOW: Duration = Duration::from_secs(15);

enum Internal {
    Connected {
        guild: u64,
        generation: u64,
        result: Result<(), String>,
    },
    Reconnected {
        guild: u64,
        generation: u64,
        /// Losses up to this epoch happened before the attempt started.
        epoch: u64,
        result: Result<(), String>,
    },
    Disconnected {
        guild: u64,
        generation: u64,
        reason: String,
    },
    RecoveryExpired {
        guild: u64,
        generation: u64,
        epoch: u64,
    },
}

enum Attempt {
    Start { generation: u64 },
    Update { generation: u64, epoch: u64 },
}

/// Tracks a voice connection that dropped mid-recording and may still be replaced.
#[derive(Debug, Default)]
struct Recovery {
    lost: Option<(u64, String)>,
}

impl Recovery {
    /// Returns true when this loss should start a recovery timer.
    fn lose(&mut self, epoch: u64, reason: String) -> bool {
        if self.lost.is_some() {
            return false; // A failed reconnect inside the window keeps the first deadline.
        }
        self.lost = Some((epoch, reason));
        true
    }

    /// A reconnect that started after the loss succeeded.
    fn recovered(&mut self, attempt_epoch: u64) -> bool {
        match self.lost {
            Some((epoch, _)) if epoch <= attempt_epoch => {
                self.lost = None;
                true
            }
            _ => false,
        }
    }

    /// The reason to finalise with, if this timer still belongs to the current loss.
    fn expired(&self, epoch: u64) -> Option<&str> {
        match &self.lost {
            Some((lost, reason)) if *lost == epoch => Some(reason),
            _ => None,
        }
    }
}

struct Session {
    generation: u64,
    voice: Voice,
    driver: Driver,
    recording: Recording,
    /// Request ID of a `start` still waiting for the voice handshake.
    pending_start: Option<u64>,
    /// Credentials that arrived during the handshake, applied once it completes.
    deferred: Option<Voice>,
    recovery: Recovery,
}

struct Recorder {
    root: PathBuf,
    sessions: HashMap<u64, Session>,
    generation: u64,
    /// Counter for voice-connection losses; orders them against reconnect attempts.
    epoch: u64,
    internal: mpsc::UnboundedSender<Internal>,
    out: Stdout,
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "discord_history_recorder=info,songbird=warn".into()),
        )
        .init();
    let Some(root) = parse_args()? else {
        return Ok(());
    };
    std::fs::create_dir_all(&root).with_context(|| format!("Cannot create {}", root.display()))?;
    let (internal, mut internal_rx) = mpsc::unbounded_channel();
    let mut recorder = Recorder {
        root,
        sessions: HashMap::new(),
        generation: 0,
        epoch: 0,
        internal,
        out: tokio::io::stdout(),
    };
    recorder
        .emit(json!({"event": "ready", "protocol": PROTOCOL, "version": env!("CARGO_PKG_VERSION")}))
        .await?;
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    let shutdown = shutdown_signal();
    tokio::pin!(shutdown);
    let result = loop {
        tokio::select! {
            line = lines.next_line() => match line {
                Ok(Some(line)) => {
                    if let Err(error) = recorder.handle_line(&line).await {
                        break Err(error);
                    }
                }
                Ok(None) => break Ok(()),
                Err(error) => break Err(error.into()),
            },
            Some(message) = internal_rx.recv() => {
                if let Err(error) = recorder.internal(message).await {
                    break Err(error);
                }
            }
            result = &mut shutdown => break result,
        }
    };
    recorder.shutdown().await;
    result
}

/// Returns the recordings directory, or `None` after printing `--version`.
fn parse_args() -> Result<Option<PathBuf>> {
    const USAGE: &str = "Usage: discord-history-recorder --recordings-dir ABSOLUTE_PATH";
    let mut args = std::env::args_os().skip(1);
    let mut root = None;
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("--version") => {
                println!(
                    "{}",
                    json!({"name": env!("CARGO_PKG_NAME"), "version": env!("CARGO_PKG_VERSION"), "protocol": PROTOCOL})
                );
                return Ok(None);
            }
            Some("--recordings-dir") => {
                root = Some(PathBuf::from(args.next().context(USAGE)?));
            }
            _ => bail!(USAGE),
        }
    }
    let root = root.context(USAGE)?;
    ensure!(
        root.is_absolute(),
        "--recordings-dir must be an absolute path"
    );
    Ok(Some(root))
}

fn driver_config() -> Config {
    // 48 kHz stereo PCM per speaker; the recorder downmixes to mono WAV.
    Config::default().decode_mode(DecodeMode::Decode(DecodeConfig::default()))
}

fn summary_json(root: &Path, summary: &Summary) -> Value {
    json!({
        "id": recording_id(root, &summary.path),
        "path": summary.path,
        "seconds": summary.seconds,
        "speakers": summary.speakers,
    })
}

/// `GUILD/STARTED_NS`, safe to show in Discord without revealing host paths.
fn recording_id(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .into_owned()
}

fn spawn_connect(
    internal: &mpsc::UnboundedSender<Internal>,
    driver: &mut Driver,
    voice: &Voice,
    attempt: Attempt,
) {
    let connect = driver.connect(voice.info());
    let internal = internal.clone();
    let guild = voice.guild_id.get();
    tokio::spawn(async move {
        let result = match tokio::time::timeout(CONNECT_TIMEOUT, connect).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(error)) => Err(error.to_string()),
            Err(_) => Err("timed out connecting to the Discord voice server".to_owned()),
        };
        let _ = internal.send(match attempt {
            Attempt::Start { generation } => Internal::Connected {
                guild,
                generation,
                result,
            },
            Attempt::Update { generation, epoch } => Internal::Reconnected {
                guild,
                generation,
                epoch,
                result,
            },
        });
    });
}

/// Finalise files first so the requested disconnect is not reported back as a failure.
async fn end_session(session: Session, failed: bool, reason: &str) -> Result<Summary> {
    let Session {
        mut driver,
        recording,
        ..
    } = session;
    let result = if failed {
        recording.fail(reason).await
    } else {
        recording.stop(reason).await
    };
    driver.leave();
    result
}

impl Recorder {
    async fn emit(&mut self, value: Value) -> Result<()> {
        let mut line = serde_json::to_vec(&value)?;
        line.push(b'\n');
        self.out.write_all(&line).await?;
        self.out.flush().await?;
        Ok(())
    }

    async fn reply(&mut self, id: Option<u64>, result: Result<Value, String>) -> Result<()> {
        let value = match result {
            Ok(Value::Object(mut fields)) => {
                fields.insert("id".into(), json!(id));
                fields.insert("ok".into(), json!(true));
                Value::Object(fields)
            }
            Ok(_) => json!({"id": id, "ok": true}),
            Err(error) if error == NOT_RECORDING => {
                json!({"id": id, "ok": false, "error": error, "code": "not_recording"})
            }
            Err(error) => json!({"id": id, "ok": false, "error": error}),
        };
        self.emit(value).await
    }

    async fn ended(
        &mut self,
        guild: u64,
        kind: &str,
        detail: &str,
        outcome: Result<Summary>,
    ) -> Result<()> {
        let (summary, error) = match outcome {
            Ok(summary) => (summary_json(&self.root, &summary), Value::Null),
            Err(error) => (Value::Null, json!(format!("{error:#}"))),
        };
        self.emit(json!({
            "event": "ended", "guild_id": guild.to_string(), "reason": kind,
            "detail": detail, "summary": summary, "error": error,
        }))
        .await
    }

    async fn handle_line(&mut self, line: &str) -> Result<()> {
        let request = if line.len() > MAX_LINE {
            None
        } else {
            serde_json::from_str::<Request>(line).ok()
        };
        let Some(request) = request else {
            // Echo the ID when possible so the caller fails fast instead of timing out.
            // Parser messages are not echoed: they can quote credential values.
            let id = serde_json::from_str::<Value>(line)
                .ok()
                .and_then(|value| value.get("id")?.as_u64());
            return self
                .reply(id, Err(format!("invalid request for protocol {PROTOCOL}")))
                .await;
        };
        match request.command {
            Command::Start(voice) => self.start(request.id, voice).await,
            Command::Update(voice) => self.update(request.id, voice).await,
            Command::Stop { guild_id, reason } => {
                self.stop(request.id, guild_id.get(), &clean_reason(reason, "stopped"))
                    .await
            }
        }
    }

    async fn start(&mut self, id: u64, voice: Voice) -> Result<()> {
        let guild = voice.guild_id.get();
        if self.sessions.contains_key(&guild) {
            return self
                .reply(
                    Some(id),
                    Err("this server is already being recorded".into()),
                )
                .await;
        }
        let recording = match Recording::start(self.root.clone(), guild, voice.channel_id.get())
            .await
        {
            Ok(recording) => recording,
            Err(error) => {
                tracing::error!(guild, error = %format!("{error:#}"), "Cannot create recording");
                return self
                    .reply(Some(id), Err("cannot create the recording files".into()))
                    .await;
            }
        };
        self.generation += 1;
        let generation = self.generation;
        let mut driver = Driver::new(driver_config());
        let internal = self.internal.clone();
        let hook: DisconnectHook = Arc::new(move |reason| {
            let _ = internal.send(Internal::Disconnected {
                guild,
                generation,
                reason,
            });
        });
        // Register before joining: speaking/identity events arrive during the handshake.
        let receiver = recording.receiver(hook);
        for event in [
            CoreEvent::SpeakingStateUpdate,
            CoreEvent::VoiceTick,
            CoreEvent::ClientDisconnect,
            CoreEvent::DriverDisconnect,
        ] {
            driver.add_global_event(event.into(), receiver.clone());
        }
        spawn_connect(
            &self.internal,
            &mut driver,
            &voice,
            Attempt::Start { generation },
        );
        tracing::info!(guild, channel = voice.channel_id.get(), path = %recording.path.display(), "Joining voice");
        self.sessions.insert(
            guild,
            Session {
                generation,
                voice,
                driver,
                recording,
                pending_start: Some(id),
                deferred: None,
                recovery: Recovery::default(),
            },
        );
        Ok(())
    }

    async fn update(&mut self, id: u64, voice: Voice) -> Result<()> {
        let guild = voice.guild_id.get();
        let result = match self.sessions.get_mut(&guild) {
            None => Err(NOT_RECORDING.to_owned()),
            Some(session)
                if voice.channel_id != session.voice.channel_id
                    || voice.user_id != session.voice.user_id =>
            {
                Err("the update does not match the recorded channel".to_owned())
            }
            Some(session) if session.pending_start.is_some() => {
                session.deferred = Some(voice);
                Ok(json!({}))
            }
            Some(session) => {
                if voice != session.voice {
                    tracing::info!(guild, endpoint = %voice.endpoint, "Applying new voice credentials");
                    let attempt = Attempt::Update {
                        generation: session.generation,
                        epoch: self.epoch,
                    };
                    spawn_connect(&self.internal, &mut session.driver, &voice, attempt);
                    session.voice = voice;
                }
                Ok(json!({}))
            }
        };
        self.reply(Some(id), result).await
    }

    async fn stop(&mut self, id: u64, guild: u64, reason: &str) -> Result<()> {
        let Some(session) = self.sessions.remove(&guild) else {
            return self.reply(Some(id), Err(NOT_RECORDING.into())).await;
        };
        if let Some(start) = session.pending_start {
            let outcome = end_session(
                session,
                true,
                "cancelled before the voice connection was ready",
            )
            .await;
            self.reply(Some(start), Err("the recording was cancelled".into()))
                .await?;
            let summary = outcome.map(|summary| summary_json(&self.root, &summary));
            return self
                .reply(Some(id), Ok(json!({"summary": summary.ok()})))
                .await;
        }
        let outcome = end_session(session, false, reason).await;
        tracing::info!(guild, reason, "Recording stopped");
        let result = outcome
            .map(|summary| json!({"summary": summary_json(&self.root, &summary)}))
            .map_err(|error| format!("{error:#}"));
        self.reply(Some(id), result).await
    }

    async fn internal(&mut self, message: Internal) -> Result<()> {
        match message {
            Internal::Connected {
                guild,
                generation,
                result,
            } => {
                let Some(session) = self
                    .sessions
                    .get_mut(&guild)
                    .filter(|session| session.generation == generation)
                else {
                    return Ok(());
                };
                let Some(id) = session.pending_start else {
                    return Ok(());
                };
                match result {
                    Ok(()) => {
                        session.pending_start = None;
                        if let Some(voice) = session.deferred.take() {
                            if voice != session.voice {
                                let attempt = Attempt::Update {
                                    generation,
                                    epoch: self.epoch,
                                };
                                spawn_connect(&self.internal, &mut session.driver, &voice, attempt);
                                session.voice = voice;
                            }
                        }
                        let path = session.recording.path.clone();
                        tracing::info!(guild, path = %path.display(), "Recording started");
                        let recording =
                            json!({"id": recording_id(&self.root, &path), "path": path});
                        self.reply(Some(id), Ok(json!({"recording": recording})))
                            .await
                    }
                    Err(error) => {
                        let session = self.sessions.remove(&guild).expect("session exists");
                        tracing::warn!(guild, %error, "Could not join voice");
                        let _ = end_session(session, true, &error).await;
                        self.reply(
                            Some(id),
                            Err(format!("could not join the voice channel: {error}")),
                        )
                        .await
                    }
                }
            }
            Internal::Reconnected {
                guild,
                generation,
                epoch,
                result,
            } => {
                let Some(session) = self
                    .sessions
                    .get_mut(&guild)
                    .filter(|session| session.generation == generation)
                else {
                    return Ok(());
                };
                match result {
                    Ok(()) if session.recovery.recovered(epoch) => {
                        tracing::info!(guild, "Voice connection recovered");
                    }
                    Ok(()) => {}
                    // A lasting failure also fires DriverDisconnect, which starts recovery.
                    Err(error) => tracing::warn!(guild, %error, "Voice reconnection failed"),
                }
                Ok(())
            }
            Internal::RecoveryExpired {
                guild,
                generation,
                epoch,
            } => {
                let Some(reason) = self
                    .sessions
                    .get(&guild)
                    .filter(|session| session.generation == generation)
                    .and_then(|session| session.recovery.expired(epoch))
                    .map(str::to_owned)
                else {
                    return Ok(());
                };
                let session = self.sessions.remove(&guild).expect("session exists");
                tracing::warn!(guild, %reason, "Voice connection was not recovered");
                let outcome = end_session(session, false, &reason).await;
                self.ended(guild, "disconnected", &reason, outcome).await
            }
            Internal::Disconnected {
                guild,
                generation,
                reason,
            } => {
                let Some(session) = self
                    .sessions
                    .get_mut(&guild)
                    .filter(|session| session.generation == generation)
                else {
                    return Ok(());
                };
                if session.pending_start.is_none() {
                    // Mid-recording: wait for credentials of a new voice server.
                    self.epoch += 1;
                    let epoch = self.epoch;
                    if session.recovery.lose(epoch, reason.clone()) {
                        tracing::warn!(guild, %reason, "Voice connection lost; awaiting new voice credentials");
                        let internal = self.internal.clone();
                        tokio::spawn(async move {
                            tokio::time::sleep(RECOVERY_WINDOW).await;
                            let _ = internal.send(Internal::RecoveryExpired {
                                guild,
                                generation,
                                epoch,
                            });
                        });
                    }
                    return Ok(());
                }
                let session = self.sessions.remove(&guild).expect("session exists");
                let id = session.pending_start.expect("pending start");
                let _ = end_session(session, true, &reason).await;
                self.reply(
                    Some(id),
                    Err(format!("could not join the voice channel: {reason}")),
                )
                .await
            }
        }
    }

    async fn shutdown(&mut self) {
        let sessions = std::mem::take(&mut self.sessions);
        for (guild, session) in sessions {
            let pending = session.pending_start;
            let failed = pending.is_some();
            let outcome = end_session(session, failed, "the recorder shut down").await;
            // The parent may already be gone; the files are final either way.
            let _ = match pending {
                Some(id) => {
                    self.reply(Some(id), Err("the recorder is shutting down".into()))
                        .await
                }
                None => {
                    self.ended(guild, "shutdown", "the recorder shut down", outcome)
                        .await
                }
            };
        }
    }
}

async fn shutdown_signal() -> Result<()> {
    #[cfg(unix)]
    {
        let mut terminate =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        tokio::select! {
            result = tokio::signal::ctrl_c() => result?,
            _ = terminate.recv() => {},
        }
    }
    #[cfg(not(unix))]
    tokio::signal::ctrl_c().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::Recovery;

    #[test]
    fn a_reconnect_started_after_the_loss_recovers_it() {
        let mut recovery = Recovery::default();
        assert!(recovery.lose(1, "voice server moved".into()));
        assert!(
            !recovery.recovered(0),
            "an attempt from before the loss proves nothing"
        );
        assert_eq!(recovery.expired(1), Some("voice server moved"));
        assert!(recovery.recovered(1));
        assert_eq!(
            recovery.expired(1),
            None,
            "the old timer must not end the recording"
        );
    }

    #[test]
    fn repeated_failures_keep_the_first_deadline() {
        let mut recovery = Recovery::default();
        assert!(recovery.lose(1, "first".into()));
        assert!(!recovery.lose(2, "second".into()));
        assert_eq!(recovery.expired(2), None);
        assert_eq!(recovery.expired(1), Some("first"));
    }

    #[test]
    fn a_later_loss_needs_a_later_reconnect() {
        let mut recovery = Recovery::default();
        assert!(recovery.lose(1, "first".into()));
        assert!(recovery.recovered(1));
        assert!(recovery.lose(2, "second".into()));
        assert!(
            !recovery.recovered(1),
            "a stale success must not hide the new loss"
        );
        assert_eq!(recovery.expired(2), Some("second"));
    }
}
