//! Streams decoded audio to disk without buffering a whole session in memory.
//!
//! Adapted from distream (MIT, virtualCrypto-discord): the WAV layout, mixing and
//! speaker tracking are unchanged. Disconnects are reported to the controller
//! instead of finalising here, so the manifest records why a recording ended.
use std::{
    collections::{HashMap, VecDeque},
    fs::{self, File, OpenOptions},
    io::{BufWriter, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result};
use async_trait::async_trait;
use serde::Serialize;
use songbird::{
    events::context_data::{DisconnectData, DisconnectKind, DisconnectReason},
    Event, EventContext, EventHandler,
};
use tokio::{
    sync::{mpsc, Mutex},
    task::JoinHandle,
};

const SAMPLE_RATE: u32 = 48_000;
const SAMPLES_PER_TICK: usize = 960;
const TICKS_PER_SECOND: u64 = 50;
const SEGMENT_TICKS: u64 = 60 * 60 * TICKS_PER_SECOND;
type Input = Arc<Mutex<Option<mpsc::Sender<Command>>>>;
/// Tells the controller that this recording can no longer receive audio.
pub type DisconnectHook = Arc<dyn Fn(String) + Send + Sync>;

pub struct Recording {
    pub path: PathBuf,
    input: Input,
    worker: JoinHandle<Result<Summary>>,
}

#[derive(Clone)]
pub struct Receiver {
    input: Input,
    on_disconnect: DisconnectHook,
}

enum Command {
    User { ssrc: u32, user_id: u64 },
    UserLeft(u64),
    Tick(Vec<Audio>),
    End { failed: bool, reason: String },
}

struct Audio {
    ssrc: u32,
    samples: Vec<i16>,
    concealed: bool,
}

pub struct Summary {
    pub path: PathBuf,
    pub seconds: f64,
    pub speakers: usize,
}

impl Recording {
    pub async fn start(root: PathBuf, guild_id: u64, channel_id: u64) -> Result<Self> {
        let writer = tokio::task::spawn_blocking(move || {
            DiskRecorder::create(&root, guild_id, channel_id, SEGMENT_TICKS)
        })
        .await??;
        let path = writer.path.clone();
        // Five seconds of bounded buffering; disk I/O stays off the voice task.
        let (tx, mut rx) = mpsc::channel(250);
        let input = Arc::new(Mutex::new(Some(tx)));
        let worker = tokio::task::spawn_blocking(move || {
            let mut writer = writer;
            let result = (|| {
                let mut end = (false, None);
                while let Some(command) = rx.blocking_recv() {
                    match command {
                        Command::User { ssrc, user_id } => writer.user(ssrc, user_id),
                        Command::UserLeft(user_id) => writer.user_left(user_id),
                        Command::Tick(audio) => writer.tick(audio)?,
                        Command::End { failed, reason } => end = (failed, Some(reason)),
                    }
                }
                writer.finish(end.0, end.1.as_deref())
            })();
            if let Err(error) = &result {
                tracing::error!(path = %writer.path.display(), %error, "Recording failed");
                let _ = writer.checkpoint();
                let _ = writer.manifest("failed", Some(&format!("{error:#}")));
            }
            result
        });
        Ok(Self {
            path,
            input,
            worker,
        })
    }

    pub fn receiver(&self, on_disconnect: DisconnectHook) -> Receiver {
        Receiver {
            input: self.input.clone(),
            on_disconnect,
        }
    }

    /// Finalise normally; `reason` is stored in the manifest.
    pub async fn stop(self, reason: &str) -> Result<Summary> {
        self.finish(false, reason).await
    }

    /// Finalise with status `failed`, e.g. when the voice connection never came up.
    pub async fn fail(self, reason: &str) -> Result<Summary> {
        self.finish(true, reason).await
    }

    async fn finish(self, failed: bool, reason: &str) -> Result<Summary> {
        // Stop accepting events, then drain queued and in-flight audio before finalising.
        if let Some(tx) = self.input.lock().await.take() {
            // A worker that already failed reports its own error below.
            let _ = tx
                .send(Command::End {
                    failed,
                    reason: reason.to_owned(),
                })
                .await;
        }
        self.worker.await.context("Recording worker panicked")?
    }
}

#[async_trait]
impl EventHandler for Receiver {
    async fn act(&self, event: &EventContext<'_>) -> Option<Event> {
        let mut input = self.input.lock().await;
        // A stopped recording ignores late events, including its own requested disconnect.
        input.as_ref()?;
        let command = match event {
            EventContext::SpeakingStateUpdate(speaking) => {
                speaking.user_id.map(|user| Command::User {
                    ssrc: speaking.ssrc,
                    user_id: user.0,
                })
            }
            EventContext::ClientDisconnect(left) => Some(Command::UserLeft(left.user_id.0)),
            EventContext::VoiceTick(tick) => Some(Command::Tick(
                tick.speaking
                    .iter()
                    .filter_map(|(&ssrc, data)| {
                        let stereo = data.decoded_voice.as_ref()?;
                        // DecodeConfig::default() gives 48 kHz stereo. Downmix both
                        // channels into mono speech tracks.
                        let (pairs, _) = stereo.as_chunks::<2>();
                        let samples = pairs
                            .iter()
                            .map(|&[left, right]| ((i32::from(left) + i32::from(right)) / 2) as i16)
                            .collect();
                        Some(Audio {
                            ssrc,
                            samples,
                            concealed: data.packet.is_none(),
                        })
                    })
                    .collect(),
            )),
            EventContext::DriverDisconnect(disconnect) => {
                let reason = describe(disconnect);
                tracing::warn!(%reason, "Voice connection ended");
                // The controller finalises the files and releases the gateway voice state.
                (self.on_disconnect)(reason);
                return None;
            }
            _ => None,
        };
        if let Some(command) = command {
            self.forward(&mut input, command).await;
        }
        None
    }
}

impl Receiver {
    /// Queue one command. A dead writer releases the voice connection instead of
    /// leaving the bot in the channel without saving anything.
    async fn forward(&self, input: &mut Option<mpsc::Sender<Command>>, command: Command) {
        let Some(tx) = input.as_ref() else {
            return;
        };
        if tx.send(command).await.is_err() {
            tracing::error!("Recording worker stopped; no further audio can be saved");
            input.take();
            (self.on_disconnect)("the recording could not be written to disk".into());
        }
    }
}

/// Short, user-facing text: it is shown in Discord and stored in the manifest.
fn describe(disconnect: &DisconnectData<'_>) -> String {
    let what = match disconnect.kind {
        DisconnectKind::Connect | DisconnectKind::Reconnect => "could not reach the voice server",
        _ => "the voice connection was lost",
    };
    match &disconnect.reason {
        None | Some(DisconnectReason::Requested) => "the voice connection was closed".into(),
        Some(DisconnectReason::WsClosed(Some(code))) => {
            format!("{what} (closed by Discord: {code:?})")
        }
        Some(DisconnectReason::WsClosed(None)) => format!("{what} (connection closed)"),
        Some(DisconnectReason::TimedOut) => format!("{what} (timed out)"),
        Some(DisconnectReason::Io) => format!("{what} (network error)"),
        Some(reason) => format!("{what} ({reason:?})"),
    }
}

#[derive(Serialize)]
struct Speaker {
    stream: usize,
    ssrc: u32,
    #[serde(serialize_with = "serialize_user_id")]
    user_id: Option<u64>,
    file_prefix: String,
    #[serde(skip)]
    pending: VecDeque<i16>,
    #[serde(skip)]
    file: Option<WavFile>,
}

fn serialize_user_id<S: serde::Serializer>(
    user_id: &Option<u64>,
    serializer: S,
) -> std::result::Result<S::Ok, S::Error> {
    // Discord snowflakes exceed JavaScript's exact integer range.
    user_id.map(|id| id.to_string()).serialize(serializer)
}

struct DiskRecorder {
    path: PathBuf,
    guild_id: u64,
    channel_id: u64,
    started_unix_ms: u128,
    ticks: u64,
    part: u64,
    part_ticks: u64,
    segment_ticks: u64,
    mixed: WavFile,
    speakers: Vec<Speaker>,
    active: HashMap<u32, usize>,
    users: HashMap<u32, u64>,
    end_reason: Option<String>,
}

impl DiskRecorder {
    fn create(root: &Path, guild_id: u64, channel_id: u64, segment_ticks: u64) -> Result<Self> {
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?;
        let parent = root.join(guild_id.to_string());
        fs::create_dir_all(&parent).context("Cannot create recordings directory")?;
        let path = parent.join(now.as_nanos().to_string());
        fs::create_dir(&path)?;
        let mixed = WavFile::create(&path.join("mixed_0001.wav"))?;
        let writer = Self {
            path,
            guild_id,
            channel_id,
            started_unix_ms: now.as_millis(),
            ticks: 0,
            part: 1,
            part_ticks: 0,
            segment_ticks,
            mixed,
            speakers: Vec::new(),
            active: HashMap::new(),
            users: HashMap::new(),
            end_reason: None,
        };
        writer.manifest("recording", None)?;
        Ok(writer)
    }

    fn user(&mut self, ssrc: u32, user_id: u64) {
        self.users.insert(ssrc, user_id);
        if let Some(&index) = self.active.get(&ssrc) {
            let speaker = &mut self.speakers[index];
            if speaker.user_id.is_some_and(|old| old != user_id) {
                // SSRC reuse must not overwrite a previous participant's identity.
                self.active.remove(&ssrc);
            } else {
                speaker.user_id = Some(user_id);
            }
        }
    }

    fn user_left(&mut self, user_id: u64) {
        self.users.retain(|ssrc, user| {
            if *user == user_id {
                self.active.remove(ssrc);
                false
            } else {
                true
            }
        });
    }

    fn tick(&mut self, audio: Vec<Audio>) -> Result<()> {
        for frame in audio {
            if frame.samples.is_empty() {
                continue;
            }
            let index = *self.active.entry(frame.ssrc).or_insert_with(|| {
                let index = self.speakers.len();
                self.speakers.push(Speaker {
                    stream: index + 1,
                    ssrc: frame.ssrc,
                    user_id: self.users.get(&frame.ssrc).copied(),
                    file_prefix: format!("speaker_{:04}_ssrc_{}", index + 1, frame.ssrc),
                    pending: VecDeque::new(),
                    file: None,
                });
                index
            });
            let pending = &mut self.speakers[index].pending;
            // Keep audio beyond 20ms for later ticks instead of truncating long packets.
            // Concealment must not cover audio still queued from a real packet.
            if !frame.concealed || pending.is_empty() {
                pending.extend(frame.samples);
            }
        }
        self.write_tick()
    }

    fn write_tick(&mut self) -> Result<()> {
        if self.part_ticks == self.segment_ticks {
            self.checkpoint()?;
            self.part += 1;
            self.part_ticks = 0;
            self.mixed = WavFile::create(&self.path.join(format!("mixed_{:04}.wav", self.part)))?;
            for speaker in &mut self.speakers {
                speaker.file = None;
            }
        }
        let offset = self.part_ticks * SAMPLES_PER_TICK as u64;
        let mut mix = [0_i64; SAMPLES_PER_TICK];
        for speaker in &mut self.speakers {
            if speaker.pending.is_empty() {
                continue;
            }
            let mut samples = [0_i16; SAMPLES_PER_TICK];
            for sample in &mut samples {
                if let Some(value) = speaker.pending.pop_front() {
                    *sample = value;
                } else {
                    break;
                }
            }
            for (sum, sample) in mix.iter_mut().zip(samples) {
                *sum += i64::from(sample);
            }
            if speaker.file.is_none() {
                speaker.file = Some(WavFile::create(
                    &self
                        .path
                        .join(format!("{}_{:04}.wav", speaker.file_prefix, self.part)),
                )?);
            }
            speaker.file.as_mut().unwrap().append_at(offset, &samples)?;
        }
        let mixed = mix.map(|sample| sample.clamp(i64::from(i16::MIN), i64::from(i16::MAX)) as i16);
        self.mixed.append_at(offset, &mixed)?;
        self.ticks += 1;
        self.part_ticks += 1;
        if self.ticks.is_multiple_of(TICKS_PER_SECOND) {
            self.checkpoint()?;
        }
        Ok(())
    }

    fn checkpoint(&mut self) -> Result<()> {
        let length = self.part_ticks * SAMPLES_PER_TICK as u64;
        self.mixed.checkpoint(length)?;
        for speaker in &mut self.speakers {
            if let Some(file) = &mut speaker.file {
                file.checkpoint(length)?;
            }
        }
        self.manifest("recording", None)
    }

    fn manifest(&self, status: &str, error: Option<&str>) -> Result<()> {
        let manifest = serde_json::json!({
            "status": status, "error": error,
            "guild_id": self.guild_id.to_string(), "channel_id": self.channel_id.to_string(),
            "started_unix_ms": self.started_unix_ms,
            "sample_rate": SAMPLE_RATE, "channels": 1, "bits_per_sample": 16,
            "duration_seconds": self.ticks as f64 / TICKS_PER_SECOND as f64,
            "segment_seconds": self.segment_ticks as f64 / TICKS_PER_SECOND as f64,
            "end_reason": self.end_reason,
            "mixed_file_pattern": "mixed_NNNN.wav", "speakers": self.speakers,
        });
        let temporary = self.path.join("manifest.json.tmp");
        fs::write(&temporary, serde_json::to_vec_pretty(&manifest)?)?;
        fs::rename(temporary, self.path.join("manifest.json"))?;
        Ok(())
    }

    fn finish(&mut self, failed: bool, reason: Option<&str>) -> Result<Summary> {
        while self
            .speakers
            .iter()
            .any(|speaker| !speaker.pending.is_empty())
        {
            self.write_tick()?;
        }
        self.checkpoint()?;
        self.end_reason = reason.map(str::to_owned);
        if failed {
            self.manifest("failed", reason)?;
        } else {
            self.manifest("completed", None)?;
        }
        tracing::info!(path = %self.path.display(), ticks = self.ticks, speakers = self.speakers.len(), failed, "Recording saved");
        Ok(Summary {
            path: self.path.clone(),
            seconds: self.ticks as f64 / TICKS_PER_SECOND as f64,
            speakers: self.speakers.len(),
        })
    }
}

/// Standard PCM WAV with sparse zero-filled gaps for late/quiet speakers.
/// Checkpoints update headers so files are playable before the recording stops.
struct WavFile {
    file: BufWriter<File>,
    samples: u64,
}

impl WavFile {
    fn create(path: &Path) -> Result<Self> {
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
            .with_context(|| format!("Cannot create {}", path.display()))?;
        let mut writer = Self {
            file: BufWriter::new(file),
            samples: 0,
        };
        writer.checkpoint(0)?;
        Ok(writer)
    }

    fn append_at(&mut self, offset: u64, samples: &[i16]) -> Result<()> {
        anyhow::ensure!(
            offset >= self.samples,
            "Audio would overwrite an earlier frame"
        );
        if offset != self.samples {
            self.file.seek(SeekFrom::Start(44 + offset * 2))?;
        }
        let bytes: Vec<u8> = samples
            .iter()
            .flat_map(|sample| sample.to_le_bytes())
            .collect();
        self.file.write_all(&bytes)?;
        self.samples = offset + samples.len() as u64;
        Ok(())
    }

    fn checkpoint(&mut self, samples: u64) -> Result<()> {
        self.samples = self.samples.max(samples);
        let bytes =
            u32::try_from(self.samples * 2).context("WAV exceeds 4 GiB; segment too long")?;
        let riff_size = bytes.checked_add(36).context("WAV exceeds 4 GiB")?;
        self.file.seek(SeekFrom::Start(0))?;
        self.file.write_all(b"RIFF")?;
        self.file.write_all(&riff_size.to_le_bytes())?;
        self.file.write_all(b"WAVEfmt ")?;
        self.file.write_all(&16_u32.to_le_bytes())?;
        self.file.write_all(&1_u16.to_le_bytes())?; // PCM
        self.file.write_all(&1_u16.to_le_bytes())?; // mono
        self.file.write_all(&SAMPLE_RATE.to_le_bytes())?;
        self.file.write_all(&(SAMPLE_RATE * 2).to_le_bytes())?;
        self.file.write_all(&2_u16.to_le_bytes())?;
        self.file.write_all(&16_u16.to_le_bytes())?;
        self.file.write_all(b"data")?;
        self.file.write_all(&bytes.to_le_bytes())?;
        self.file.flush()?;
        self.file.get_ref().set_len(44 + u64::from(bytes))?;
        self.file.seek(SeekFrom::Start(44 + u64::from(bytes)))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn audio(ssrc: u32, value: i16) -> Audio {
        Audio {
            ssrc,
            samples: vec![value; SAMPLES_PER_TICK],
            concealed: false,
        }
    }
    fn samples(path: &Path) -> Vec<i16> {
        let reader = hound::WavReader::open(path).unwrap();
        assert_eq!(reader.spec().sample_rate, SAMPLE_RATE);
        assert_eq!(reader.spec().channels, 1);
        reader.into_samples().map(Result::unwrap).collect()
    }

    #[test]
    fn all_speakers_overlap_silence_and_late_join_are_preserved() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut writer = DiskRecorder::create(root.path(), 1, 2, SEGMENT_TICKS)?;
        writer.user(10, 100);
        writer.tick(vec![audio(10, 1000)])?;
        writer.tick(vec![])?;
        writer.tick(vec![audio(10, 2000), audio(20, 3000)])?;
        writer.user(20, 200);
        writer.tick(vec![])?;
        let summary = writer.finish(false, None)?;
        assert_eq!(summary.speakers, 2);
        assert_eq!(
            samples(&summary.path.join("mixed_0001.wav")),
            [vec![1000; 960], vec![0; 960], vec![5000; 960], vec![0; 960]].concat()
        );
        assert_eq!(
            samples(&summary.path.join("speaker_0001_ssrc_10_0001.wav")),
            [vec![1000; 960], vec![0; 960], vec![2000; 960], vec![0; 960]].concat()
        );
        assert_eq!(
            samples(&summary.path.join("speaker_0002_ssrc_20_0001.wav")),
            [vec![0; 1920], vec![3000; 960], vec![0; 960]].concat()
        );
        let manifest: serde_json::Value =
            serde_json::from_slice(&fs::read(summary.path.join("manifest.json"))?)?;
        assert_eq!(manifest["status"], "completed");
        assert_eq!(manifest["speakers"][1]["user_id"], "200");
        Ok(())
    }

    #[test]
    fn rotation_keeps_frames_and_never_overwrites_previous_sessions() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut writer = DiskRecorder::create(root.path(), 1, 2, 2)?;
        for value in [100, 200, 300] {
            writer.tick(vec![audio(10, value)])?;
        }
        let summary = writer.finish(false, None)?;
        assert_eq!(
            samples(&summary.path.join("mixed_0001.wav")),
            [vec![100; 960], vec![200; 960]].concat()
        );
        assert_eq!(
            samples(&summary.path.join("mixed_0002.wav")),
            vec![300; 960]
        );
        assert_eq!(
            samples(&summary.path.join("speaker_0001_ssrc_10_0002.wav")),
            vec![300; 960]
        );
        assert_ne!(
            summary.path,
            DiskRecorder::create(root.path(), 1, 2, 2)?.path
        );
        Ok(())
    }

    #[test]
    fn long_packets_are_drained_and_mixing_does_not_overflow() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut writer = DiskRecorder::create(root.path(), 1, 2, SEGMENT_TICKS)?;
        let long = Audio {
            ssrc: 10,
            samples: vec![30_000; 1920],
            concealed: false,
        };
        writer.tick(vec![long, audio(20, 30_000)])?;
        let summary = writer.finish(false, None)?;
        assert_eq!(
            samples(&summary.path.join("mixed_0001.wav")),
            [vec![i16::MAX; 960], vec![30_000; 960]].concat()
        );
        Ok(())
    }

    #[test]
    fn rejoining_and_reused_ssrc_keep_separate_identities() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut writer = DiskRecorder::create(root.path(), 1, 2, SEGMENT_TICKS)?;
        writer.user(10, 100);
        writer.tick(vec![audio(10, 1000)])?;
        writer.user_left(100);
        writer.user(10, 200);
        writer.tick(vec![audio(10, 2000)])?;
        writer.finish(false, None)?;
        assert_eq!(writer.speakers.len(), 2);
        assert_eq!(writer.speakers[0].user_id, Some(100));
        assert_eq!(writer.speakers[1].user_id, Some(200));
        Ok(())
    }

    #[test]
    fn checkpoint_produces_playable_audio_before_stop() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut writer = DiskRecorder::create(root.path(), 1, 2, SEGMENT_TICKS)?;
        writer.tick(vec![audio(10, 1234)])?;
        writer.checkpoint()?;
        assert_eq!(
            samples(&writer.path.join("mixed_0001.wav")),
            vec![1234; 960]
        );
        Ok(())
    }

    #[tokio::test]
    async fn stop_drains_queued_audio_and_disables_old_receiver() -> Result<()> {
        let root = tempfile::tempdir()?;
        let recording = Recording::start(root.path().to_owned(), 1, 2).await?;
        let receiver = recording.receiver(Arc::new(|_| {}));
        {
            let input = receiver.input.lock().await;
            let tx = input.as_ref().unwrap();
            tx.send(Command::Tick(vec![audio(10, 100), audio(20, 200)]))
                .await?;
            tx.send(Command::Tick(vec![audio(30, 300)])).await?;
        }
        let summary = recording.stop("requested").await?;
        assert!(receiver.input.lock().await.is_none());
        assert_eq!(summary.speakers, 3);
        assert_eq!(
            samples(&summary.path.join("mixed_0001.wav")),
            vec![300; 1920]
        );
        let manifest: serde_json::Value =
            serde_json::from_slice(&fs::read(summary.path.join("manifest.json"))?)?;
        assert_eq!(manifest["status"], "completed");
        assert_eq!(manifest["end_reason"], "requested");
        assert!(manifest["error"].is_null());
        Ok(())
    }

    #[tokio::test]
    async fn failed_connections_are_marked_failed_with_the_reason() -> Result<()> {
        let root = tempfile::tempdir()?;
        let recording = Recording::start(root.path().to_owned(), 1, 2).await?;
        let summary = recording.fail("voice server refused").await?;
        let manifest: serde_json::Value =
            serde_json::from_slice(&fs::read(summary.path.join("manifest.json"))?)?;
        assert_eq!(manifest["status"], "failed");
        assert_eq!(manifest["error"], "voice server refused");
        assert_eq!(manifest["end_reason"], "voice server refused");
        assert_eq!(summary.seconds, 0.0);
        Ok(())
    }

    #[tokio::test]
    async fn a_dead_writer_asks_the_controller_to_release_voice() -> Result<()> {
        let root = tempfile::tempdir()?;
        let recording = Recording::start(root.path().to_owned(), 1, 2).await?;
        let (tx, mut rx) = mpsc::unbounded_channel();
        let receiver = recording.receiver(Arc::new(move |reason| {
            let _ = tx.send(reason);
        }));
        // Simulate the worker stopping (for example, a full disk) while audio arrives.
        let (sender, closed) = mpsc::channel(1);
        drop(closed);
        let mut input = Some(sender);
        receiver.forward(&mut input, Command::Tick(vec![])).await;
        assert!(input.is_none());
        assert_eq!(rx.try_recv()?, "the recording could not be written to disk");
        // Nothing is reported for a healthy writer.
        let mut healthy = receiver.input.lock().await.clone();
        receiver.forward(&mut healthy, Command::Tick(vec![])).await;
        assert!(healthy.is_some() && rx.try_recv().is_err());
        drop(healthy);
        assert!(recording.stop("requested").await?.path.exists());
        Ok(())
    }
}
