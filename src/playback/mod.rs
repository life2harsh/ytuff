mod state;

use crate::core::track::Track;
use crate::core::Core;
use crate::media_controls::MediaSession;
use crate::proxy::apply_command_proxy;
use crate::sources::soundcloud::SoundCloudClient;
use rodio::buffer::SamplesBuffer;
use rodio::cpal::traits::{DeviceTrait, HostTrait};
use rodio::{Decoder, OutputStream, OutputStreamHandle, Sink, Source};
use rustfft::{algorithm::Radix4, Fft, FftDirection};
use state::{Effect, Event, PlayerState, TrackStartMode, AUTOPLAY_REFILL_THRESHOLD};
pub use state::{CollectionKind, RepeatMode};
use std::collections::VecDeque;
use std::fs::File;
use std::io::{BufReader, Cursor, ErrorKind, Read, Seek};
use std::panic::{self, AssertUnwindSafe};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::OnceLock;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use symphonia::core::audio::SampleBuffer;
use symphonia::core::codecs::DecoderOptions;
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::FormatOptions;
use symphonia::core::io::{MediaSource, MediaSourceStream};
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;
use symphonia::default::{get_codecs, get_probe};

const AUTOPLAY_FETCH_LIMIT: usize = 24;
const AUTOPLAY_TARGET_QUEUE_LEN: usize = 12;

const FFMPEG_CHANNELS: u16 = 2;
const FFMPEG_SAMPLE_RATE: u32 = 48_000;

const FFMPEG_START_TIMEOUT: Duration = Duration::from_secs(10);
const FFMPEG_IDLE_TIMEOUT: Duration = Duration::from_secs(8);
const FFMPEG_RECV_TIMEOUT: Duration = Duration::from_millis(100);
const FFMPEG_BUFFER_CHUNKS: usize = 32;

#[allow(dead_code)]
pub enum PlaybackCommand {
    PlayIndex(usize),
    PlayNow(String),
    PlayTrack(String),
    PlayCollection {
        ids: Vec<String>,
        start_index: usize,
        kind: CollectionKind,
    },
    PrefetchTrack(String),
    PlayFile(String),
    Pause,
    Resume,
    Stop,
    Enqueue(String),
    EnqueueMany(Vec<String>),
    ClearQueue,
    TogglePause,
    Next,
    Prev,
    Quit,
    VolumeUp,
    VolumeDown,
    ToggleMute,
    SetVolume(f32),
    SkipForward(u64),
    SkipBackward(u64),
    SeekTo(u64),
    ToggleVisualizer,
    ToggleAutoplay,
    ToggleRepeat,
    ToggleShuffle,
    SetAutoplay(bool),
    ListDevices,
    SwitchDevice(String),
    Prepared(Result<(Sink, u64), String>, String, u64, bool, bool),
}


pub struct PlaybackHandle {
    pub tx: Sender<PlaybackCommand>,
    pub position_rx: Arc<Mutex<Option<(u64, u64, bool)>>>,
    pub devices_rx: Receiver<Vec<(String, bool)>>,
    pub autoplay_rx: Receiver<bool>,
    pub repeat_rx: Receiver<RepeatMode>,
    pub shuffle_rx: Receiver<bool>,
    pub volume_rx: Receiver<f32>,
    pub visualizer_rx: Receiver<Vec<f32>>,
    pub msg_rx: Receiver<String>,
}

struct VisualizerSource<S> {
    inner: S,
    fft_processor: Arc<Mutex<FftProcessor>>,
    visualizer_tx: Sender<Vec<f32>>,
    visualizer_enabled: Arc<Mutex<bool>>,
}

impl<S> VisualizerSource<S> {
    fn new(
        inner: S,
        fft_processor: Arc<Mutex<FftProcessor>>,
        visualizer_tx: Sender<Vec<f32>>,
        visualizer_enabled: Arc<Mutex<bool>>,
    ) -> Self {
        Self {
            inner,
            fft_processor,
            visualizer_tx,
            visualizer_enabled,
        }
    }
}

impl<S> Iterator for VisualizerSource<S>
where
    S: Source<Item = f32>,
{
    type Item = f32;

    fn next(&mut self) -> Option<Self::Item> {
        let sample = self.inner.next()?;

        if *self.visualizer_enabled.lock().unwrap() {
            if let Ok(mut processor) = self.fft_processor.lock() {
                processor.add_sample(sample);
                if let Some(bands) = processor.get_bands() {
                    self.visualizer_tx.send(bands).ok();
                }
            }
        }

        Some(sample)
    }
}

impl<S> Source for VisualizerSource<S>
where
    S: Source<Item = f32>,
{
    fn current_frame_len(&self) -> Option<usize> {
        self.inner.current_frame_len()
    }

    fn channels(&self) -> u16 {
        self.inner.channels()
    }

    fn sample_rate(&self) -> u32 {
        self.inner.sample_rate()
    }

    fn total_duration(&self) -> Option<Duration> {
        self.inner.total_duration()
    }

    fn try_seek(&mut self, pos: Duration) -> Result<(), rodio::source::SeekError> {
        self.inner.try_seek(pos)
    }
}

struct FftProcessor {
    fft: Radix4<f32>,
    buffer_size: usize,
    sample_buffer: VecDeque<f32>,
    sample_count: usize,
}

impl FftProcessor {
    fn new(buffer_size: usize) -> Self {
        FftProcessor {
            fft: Radix4::new(buffer_size, FftDirection::Forward),
            buffer_size,
            sample_buffer: VecDeque::with_capacity(buffer_size),
            sample_count: 0,
        }
    }

    fn add_sample(&mut self, sample: f32) {
        self.sample_buffer.push_back(sample);
        if self.sample_buffer.len() > self.buffer_size {
            self.sample_buffer.pop_front();
        }
        self.sample_count += 1;
    }

    fn get_bands(&mut self) -> Option<Vec<f32>> {
        if self.sample_count % 512 != 0 {
            return None;
        }

        if self.sample_buffer.len() < self.buffer_size {
            return Some(vec![0.0; 32]);
        }

        use num_complex::Complex;
        let mut input: Vec<Complex<f32>> = self
            .sample_buffer
            .iter()
            .map(|&s| Complex::new(s, 0.0))
            .collect();

        self.fft.process(&mut input);

        let num_bands = 32;
        let mut bands = vec![0.0f32; num_bands];
        let samples_per_band = self.buffer_size / num_bands;

        for (i, band) in bands.iter_mut().enumerate() {
            if i == 0 {
                let start = i * samples_per_band;
                let end = (i + 1) * samples_per_band;
                let magnitude: f32 = input[start..end].iter().map(|c| c.norm()).sum::<f32>()
                    / samples_per_band as f32;
                *band = if magnitude > 0.2 {
                    (magnitude * 1.5).min(0.85)
                } else {
                    0.0
                };
                continue;
            }
            let start = i * samples_per_band;
            let end = (i + 1) * samples_per_band;
            let magnitude: f32 =
                input[start..end].iter().map(|c| c.norm()).sum::<f32>() / samples_per_band as f32;
            let threshold = if i >= 15 && i <= 18 { 0.25 } else { 0.08 };
            let scale = if i >= 15 && i <= 18 { 1.2 } else { 2.0 };
            *band = if magnitude > threshold {
                (magnitude * scale).min(0.85)
            } else {
                0.0
            };
        }

        Some(bands)
    }
}

fn panic_message(payload: Box<dyn std::any::Any + Send>) -> String {
    if let Some(msg) = payload.downcast_ref::<&str>() {
        (*msg).to_string()
    } else if let Some(msg) = payload.downcast_ref::<String>() {
        msg.clone()
    } else {
        "unknown decoder panic".to_string()
    }
}

fn track_label(label: &str) -> String {
    Path::new(label)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(label)
        .to_string()
}

fn catch_decoder_init<T, F>(f: F) -> Result<T, Box<dyn std::any::Any + Send>>
where
    F: FnOnce() -> T,
{
    static DECODER_PANIC_GUARD: OnceLock<Mutex<()>> = OnceLock::new();
    let guard = DECODER_PANIC_GUARD.get_or_init(|| Mutex::new(())).lock();

    let previous_hook = panic::take_hook();
    panic::set_hook(Box::new(|_| {}));
    let result = panic::catch_unwind(AssertUnwindSafe(f));
    panic::set_hook(previous_hook);

    if let Ok(guard) = guard {
        drop(guard);
    }

    result
}

fn decoder_from_reader<R>(reader: R, label: &str) -> anyhow::Result<Decoder<BufReader<R>>>
where
    R: Read + Seek + Send + Sync + 'static,
{
    let shown = track_label(label);
    let decoder =
        catch_decoder_init(|| Decoder::new(BufReader::new(reader))).map_err(|payload| {
            anyhow::anyhow!(
                "Decoder crashed while opening {}: {}",
                shown,
                panic_message(payload)
            )
        })?;

    decoder.map_err(|err| anyhow::anyhow!("Could not decode {}: {}", shown, err))
}

fn sink_from_reader<R>(
    handle: &OutputStreamHandle,
    reader: R,
    label: &str,
    fft_processor: Arc<Mutex<FftProcessor>>,
    visualizer_tx: Sender<Vec<f32>>,
    visualizer_enabled: Arc<Mutex<bool>>,
    volume: f32,
) -> anyhow::Result<(Sink, u64)>
where
    R: Read + Seek + Send + Sync + 'static,
{
    let source = decoder_from_reader(reader, label)?;
    let duration = source.total_duration().map(|d| d.as_secs()).unwrap_or(0);
    sink_from_source(
        handle,
        source.convert_samples(),
        duration,
        fft_processor,
        visualizer_tx,
        visualizer_enabled,
        volume,
    )
}

fn sink_from_source<S>(
    handle: &OutputStreamHandle,
    source: S,
    duration: u64,
    fft_processor: Arc<Mutex<FftProcessor>>,
    visualizer_tx: Sender<Vec<f32>>,
    visualizer_enabled: Arc<Mutex<bool>>,
    volume: f32,
) -> anyhow::Result<(Sink, u64)>
where
    S: Source<Item = f32> + Send + 'static,
{
    let tapped = VisualizerSource::new(source, fft_processor, visualizer_tx, visualizer_enabled);

    let sink = Sink::try_new(handle)?;
    sink.append(tapped);
    sink.set_volume(volume);
    Ok((sink, duration))
}

fn sink_from_local_file(
    handle: &OutputStreamHandle,
    path: &str,
    fft_processor: Arc<Mutex<FftProcessor>>,
    visualizer_tx: Sender<Vec<f32>>,
    visualizer_enabled: Arc<Mutex<bool>>,
    volume: f32,
) -> anyhow::Result<(Sink, u64)> {
    let file = File::open(path)?;
    let sym = symhonia_decode_from_file(&file, path)?;
    if let Some((channels, sample_rate, samples, duration)) = sym {
        let source = SamplesBuffer::new(channels, sample_rate, samples);
        return sink_from_source(
            handle,
            source,
            duration,
            fft_processor,
            visualizer_tx,
            visualizer_enabled,
            volume,
        );
    }

    let rodio_result = sink_from_reader(
        handle,
        file,
        path,
        fft_processor.clone(),
        visualizer_tx.clone(),
        visualizer_enabled.clone(),
        volume,
    );

    match rodio_result {
        Ok(ok) => Ok(ok),
        Err(rodio_err) => sink_from_ffmpeg_stream(
            handle,
            path,
            Vec::new(),
            0,
            0,
            fft_processor,
            visualizer_tx,
            visualizer_enabled,
            volume,
        )
        .map_err(|ffmpeg_err| {
            anyhow::anyhow!(
                "Could not decode local file with rodio ({}) or ffmpeg ({})",
                rodio_err,
                ffmpeg_err
            )
        }),
    }
}

fn symhonia_decode_from_file(
    file: &File,
    path: &str,
) -> anyhow::Result<Option<(u16, u32, Vec<f32>, u64)>> {
    let path = std::path::Path::new(path);
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    if !["m4a", "mp3", "flac", "ogg", "wav", "aac", "opus", "wma"].contains(&ext.as_str()) {
        return Ok(None);
    }

    let mut hint = Hint::new();
    hint.with_extension(&ext);

    let mss = MediaSourceStream::new(Box::new(file.try_clone()?), Default::default());
    let format_opts = FormatOptions {
        enable_gapless: true,
        ..Default::default()
    };
    let metadata_opts: MetadataOptions = Default::default();

    let probed = match get_probe().format(&hint, mss, &format_opts, &metadata_opts) {
        Ok(p) => p,
        Err(_) => return Ok(None),
    };

    let mut format = probed.format;
    let track = match format.default_track() {
        Some(t) => t,
        None => return Ok(None),
    };

    let track_id = track.id;
    let mut decoder = match get_codecs().make(&track.codec_params, &DecoderOptions::default()) {
        Ok(d) => d,
        Err(_) => return Ok(None),
    };

    let mut channels = None;
    let mut sample_rate = None;
    let mut samples = Vec::new();

    loop {
        let packet = match format.next_packet() {
            Ok(p) => p,
            Err(SymphoniaError::IoError(err))
                if err.kind() == std::io::ErrorKind::UnexpectedEof =>
            {
                break;
            }
            Err(_) => return Ok(None),
        };

        if packet.track_id() != track_id {
            continue;
        }

        let decoded = match decoder.decode(&packet) {
            Ok(audio_buf) => audio_buf,
            Err(SymphoniaError::DecodeError(_)) => continue,
            Err(_) => return Ok(None),
        };

        let spec = *decoded.spec();
        channels.get_or_insert(spec.channels.count() as u16);
        sample_rate.get_or_insert(spec.rate);

        let mut buf = SampleBuffer::<f32>::new(decoded.capacity() as u64, spec);
        buf.copy_interleaved_ref(decoded);
        samples.extend_from_slice(buf.samples());
    }

    let channels = match channels {
        Some(c) => c,
        None => return Ok(None),
    };
    let sample_rate = match sample_rate {
        Some(sr) => sr,
        None => return Ok(None),
    };

    let duration = if channels == 0 || sample_rate == 0 {
        0
    } else {
        samples.len() as u64 / channels as u64 / sample_rate as u64
    };

    Ok(Some((channels, sample_rate, samples, duration)))
}

#[allow(dead_code)]

fn sink_from_remote_track_at(
    handle: &OutputStreamHandle,
    track: &Track,
    sc_client: &Arc<Mutex<SoundCloudClient>>,
    fft_processor: Arc<Mutex<FftProcessor>>,
    visualizer_tx: Sender<Vec<f32>>,
    visualizer_enabled: Arc<Mutex<bool>>,
    volume: f32,
    start_at_secs: u64,
) -> anyhow::Result<(Sink, u64)> {
    let mut fallback_duration = track.dur.unwrap_or(0);
    let cached = {
        let mut client = sc_client.lock().unwrap();
        client.take_cached_audio(&track.id)
    };

    if let Some(bytes) = cached {
        let (sink, duration) = if bytes.get(4..8) == Some(b"ftyp") {
            sink_from_m4a_bytes(
                handle,
                bytes,
                fft_processor,
                visualizer_tx,
                visualizer_enabled,
                volume,
            )?
        } else {
            sink_from_reader(
                handle,
                Cursor::new(bytes),
                "cached streamed audio",
                fft_processor,
                visualizer_tx,
                visualizer_enabled,
                volume,
            )?
        };

        if start_at_secs > 0 {
            sink.try_seek(Duration::from_secs(start_at_secs))
                .map_err(|err| {
                    anyhow::anyhow!("Seek failed after opening cached remote audio: {:?}", err)
                })?;
        }

        return Ok((
            sink,
            if duration == 0 {
                fallback_duration
            } else {
                duration
            },
        ));
    }

    let stream_attempt = {
        let mut client = sc_client
            .lock()
            .map_err(|_| anyhow::anyhow!("The YouTube client is unavailable"))?;
        let stream = client.stream(track)?;
        fallback_duration = stream.duration_secs.unwrap_or(fallback_duration);
        (stream.url, stream.headers)
    };

    match sink_from_ffmpeg_stream(
        handle,
        &stream_attempt.0,
        stream_attempt.1,
        fallback_duration,
        start_at_secs,
        fft_processor.clone(),
        visualizer_tx.clone(),
        visualizer_enabled.clone(),
        volume,
    ) {
        Ok((sink, duration)) => {
            return Ok((
                sink,
                if duration == 0 {
                    fallback_duration
                } else {
                    duration
                },
            ));
        }
        Err(err) => {
            eprintln!(
                "FFmpeg streaming failed; falling back to full download playback: {}",
                err
            );
        }
    }

    let bytes = {
        let stream = {
            let mut client = sc_client
                .lock()
                .map_err(|_| anyhow::anyhow!("The YouTube client is unavailable"))?;
            client.stream(track)?
        };

        let client = sc_client
            .lock()
            .map_err(|_| anyhow::anyhow!("The YouTube client is unavailable"))?
            .clone();

        match client.download_stream(&stream.url, &stream.headers) {
            Ok(bytes) => bytes,
            Err(_) => {
                {
                    let mut shared = sc_client
                        .lock()
                        .map_err(|_| anyhow::anyhow!("The YouTube client is unavailable"))?;
                    shared.invalidate_stream(&track.id);
                }
                let retry = {
                    let mut shared = sc_client
                        .lock()
                        .map_err(|_| anyhow::anyhow!("The YouTube client is unavailable"))?;
                    shared.stream(track)?
                };
                let retry_client = sc_client
                    .lock()
                    .map_err(|_| anyhow::anyhow!("The YouTube client is unavailable"))?
                    .clone();
                retry_client.download_stream(&retry.url, &retry.headers)?
            }
        }
    };

    let (sink, duration) = if bytes.get(4..8) == Some(b"ftyp") {
        sink_from_m4a_bytes(
            handle,
            bytes,
            fft_processor,
            visualizer_tx,
            visualizer_enabled,
            volume,
        )?
    } else {
        sink_from_reader(
            handle,
            Cursor::new(bytes),
            &format!("downloaded stream {}", track.title),
            fft_processor,
            visualizer_tx,
            visualizer_enabled,
            volume,
        )?
    };

    if start_at_secs > 0 {
        sink.try_seek(Duration::from_secs(start_at_secs))
            .map_err(|err| {
                anyhow::anyhow!(
                    "Seek failed after opening downloaded remote audio: {:?}",
                    err
                )
            })?;
    }

    Ok((
        sink,
        if duration == 0 {
            fallback_duration
        } else {
            duration
        },
    ))
}

fn prefetch_next_remote_track(core: &Core, sc_client: &Arc<Mutex<SoundCloudClient>>) {
    let Some(next_id) = core.q_ids().into_iter().next() else {
        return;
    };
    let Some(track) = core.track(&next_id) else {
        return;
    };
    if !track.is_sc() {
        return;
    }

    let sc_client = Arc::clone(sc_client);
    thread::spawn(move || prefetch_remote_track_bytes(&sc_client, track));
}

fn prefetch_remote_track_bytes(sc_client: &Arc<Mutex<SoundCloudClient>>, track: Track) {
    if let Ok(mut client) = sc_client.lock() {
        let _ = client.stream(&track);
    }
}

#[allow(clippy::too_many_arguments)]
fn seek_current_sink(
    sink: &mut Option<Sink>,
    stream_handle: Option<&OutputStreamHandle>,
    current_track_id: &Option<String>,
    core: &Core,
    sc_client: &Arc<Mutex<SoundCloudClient>>,
    fft_processor: Arc<Mutex<FftProcessor>>,
    visualizer_tx: Sender<Vec<f32>>,
    visualizer_enabled: Arc<Mutex<bool>>,
    volume: f32,
    target_secs: u64,
    current_duration: &mut u64,
    elapsed_before_pause: &mut u64,
    playback_start: &mut Option<Instant>,
    is_paused: bool,
) -> anyhow::Result<()> {
    let target_secs = if *current_duration > 0 {
        target_secs.min(*current_duration)
    } else {
        target_secs
    };

    let current_track = current_track_id.as_ref().and_then(|id| core.track(id));

    if let Some(track) = current_track.as_ref().filter(|track| track.is_sc()) {
        let handle = stream_handle
            .ok_or_else(|| anyhow::anyhow!("No audio output is available for seeking"))?;

        *sink = None;

        let (new_sink, duration) = prepare_track_sink_at(
            handle,
            track,
            sc_client,
            fft_processor,
            visualizer_tx,
            visualizer_enabled,
            volume,
            target_secs,
        )?;

        if is_paused {
            new_sink.pause();
            *playback_start = None;
        } else {
            new_sink.play();
            *playback_start = Some(Instant::now());
        }

        *current_duration = duration;
        *elapsed_before_pause = target_secs;
        *sink = Some(new_sink);

        return Ok(());
    }

    let Some(active_sink) = sink.as_ref() else {
        return Ok(());
    };

    active_sink
        .try_seek(Duration::from_secs(target_secs))
        .map_err(|err| anyhow::anyhow!("Seek failed: {:?}", err))?;

    *elapsed_before_pause = target_secs;
    *playback_start = if is_paused {
        None
    } else {
        Some(Instant::now())
    };

    Ok(())
}

fn restart_sink_in_place(
    sink: &Option<Sink>,
    elapsed_before_pause: &mut u64,
    playback_start: &mut Option<Instant>,
    is_paused: &mut bool,
) -> bool {
    let Some(sink) = sink.as_ref() else {
        return false;
    };

    if sink.try_seek(Duration::ZERO).is_err() {
        return false;
    }

    *elapsed_before_pause = 0;
    *playback_start = Some(Instant::now());
    *is_paused = false;
    sink.play();
    true
}

struct VecMediaSource {
    inner: Cursor<Vec<u8>>,
    len: u64,
}

impl VecMediaSource {
    fn new(bytes: Vec<u8>) -> Self {
        let len = bytes.len() as u64;
        Self {
            inner: Cursor::new(bytes),
            len,
        }
    }
}

impl Read for VecMediaSource {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.inner.read(buf)
    }
}

impl Seek for VecMediaSource {
    fn seek(&mut self, pos: std::io::SeekFrom) -> std::io::Result<u64> {
        self.inner.seek(pos)
    }
}

impl MediaSource for VecMediaSource {
    fn is_seekable(&self) -> bool {
        true
    }

    fn byte_len(&self) -> Option<u64> {
        Some(self.len)
    }
}

struct FfmpegPcmSource {
    child: Child,
    sample_rx: mpsc::Receiver<Vec<f32>>,
    current_chunk: VecDeque<f32>,
    prebuffer: VecDeque<f32>,
    reader_done: Arc<AtomicBool>,
    idle_since: Option<Instant>,
    duration: Option<Duration>,
}

impl FfmpegPcmSource {
    fn new(
        url: &str,
        headers: &[(String, String)],
        duration_secs: u64,
        start_at_secs: u64,
    ) -> anyhow::Result<Self> {
        let mut cmd = Command::new("ffmpeg");

        cmd.arg("-nostdin")
            .arg("-loglevel")
            .arg("error")
            .arg("-reconnect")
            .arg("1")
            .arg("-reconnect_streamed")
            .arg("1")
            .arg("-reconnect_delay_max")
            .arg("5");

        let header_arg = ffmpeg_header_arg(headers);
        if !header_arg.trim().is_empty() {
            cmd.arg("-headers").arg(header_arg);
        }

        if start_at_secs > 0 {
            cmd.arg("-ss").arg(start_at_secs.to_string());
        }

        cmd.arg("-i")
            .arg(url)
            .arg("-vn")
            .arg("-f")
            .arg("f32le")
            .arg("-acodec")
            .arg("pcm_f32le")
            .arg("-ac")
            .arg(FFMPEG_CHANNELS.to_string())
            .arg("-ar")
            .arg(FFMPEG_SAMPLE_RATE.to_string())
            .arg("pipe:1")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());

        #[cfg(target_os = "windows")]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x08000000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }

        apply_command_proxy(&mut cmd);

        let mut child = cmd.spawn().map_err(|err| {
            anyhow::anyhow!("Could not launch ffmpeg for streaming playback: {err}")
        })?;

        let mut stdout = child
            .stdout
            .take()
            .ok_or_else(|| anyhow::anyhow!("ffmpeg stdout pipe was not available"))?;

        let (sample_tx, sample_rx) = mpsc::sync_channel::<Vec<f32>>(FFMPEG_BUFFER_CHUNKS);
        let reader_done = Arc::new(AtomicBool::new(false));
        let reader_done_bg = Arc::clone(&reader_done);

        thread::spawn(move || {
            let mut pending = Vec::<u8>::new();
            let mut buf = [0u8; 16 * 1024];

            loop {
                match stdout.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        pending.extend_from_slice(&buf[..n]);

                        let usable = pending.len() - (pending.len() % 4);
                        if usable == 0 {
                            continue;
                        }

                        let mut samples = Vec::with_capacity(usable / 4);
                        for chunk in pending[..usable].chunks_exact(4) {
                            samples
                                .push(f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]));
                        }

                        pending.drain(..usable);

                        if !samples.is_empty() && sample_tx.send(samples).is_err() {
                            break;
                        }
                    }
                    Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }

            reader_done_bg.store(true, Ordering::Relaxed);
        });

        let first_chunk = match sample_rx.recv_timeout(FFMPEG_START_TIMEOUT) {
            Ok(chunk) => chunk,
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(anyhow::anyhow!(
                    "ffmpeg started, but did not produce audio within {} seconds. The stream URL may have expired, stalled, or been rejected.",
                    FFMPEG_START_TIMEOUT.as_secs()
                ));
            }
        };

        let mut source = Self {
            child,
            sample_rx,
            current_chunk: VecDeque::new(),
            prebuffer: first_chunk.into(),
            reader_done,
            idle_since: None,
            duration: (duration_secs > 0).then(|| Duration::from_secs(duration_secs)),
        };

        if source.prebuffer.is_empty() {
            let _ = source.child.kill();
            let _ = source.child.wait();
            return Err(anyhow::anyhow!("ffmpeg produced an empty audio buffer"));
        }

        Ok(source)
    }

    fn terminate_child(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }

    fn pop_buffered_sample(&mut self) -> Option<f32> {
        self.prebuffer
            .pop_front()
            .or_else(|| self.current_chunk.pop_front())
    }
}

impl Iterator for FfmpegPcmSource {
    type Item = f32;

    fn next(&mut self) -> Option<Self::Item> {
        if let Some(sample) = self.pop_buffered_sample() {
            self.idle_since = None;
            return Some(sample);
        }

        match self.sample_rx.recv_timeout(FFMPEG_RECV_TIMEOUT) {
            Ok(chunk) => {
                self.current_chunk = chunk.into();
                self.idle_since = None;
                self.current_chunk.pop_front()
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => None,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if self.reader_done.load(Ordering::Relaxed) {
                    return None;
                }

                match self.child.try_wait() {
                    Ok(Some(_)) => return None,
                    Err(_) => return None,
                    Ok(None) => {}
                }

                let idle_since = self.idle_since.get_or_insert_with(Instant::now);
                if idle_since.elapsed() >= FFMPEG_IDLE_TIMEOUT {
                    self.terminate_child();
                    return None;
                }

                Some(0.0)
            }
        }
    }
}

impl Source for FfmpegPcmSource {
    fn current_frame_len(&self) -> Option<usize> {
        None
    }

    fn channels(&self) -> u16 {
        FFMPEG_CHANNELS
    }

    fn sample_rate(&self) -> u32 {
        FFMPEG_SAMPLE_RATE
    }

    fn total_duration(&self) -> Option<Duration> {
        self.duration
    }
}

impl Drop for FfmpegPcmSource {
    fn drop(&mut self) {
        self.terminate_child();
    }
}

fn ffmpeg_header_arg(headers: &[(String, String)]) -> String {
    let mut out = String::new();

    for (name, value) in headers {
        let name = name.trim();
        if name.is_empty() || name.contains(':') {
            continue;
        }

        let value = value.replace('\r', "").replace('\n', "");
        if value.trim().is_empty() {
            continue;
        }

        out.push_str(name);
        out.push_str(": ");
        out.push_str(&value);
        out.push_str("\r\n");
    }

    out
}

pub(crate) fn decode_m4a_bytes(bytes: Vec<u8>) -> anyhow::Result<(u16, u32, Vec<f32>)> {
    let mss = MediaSourceStream::new(Box::new(VecMediaSource::new(bytes)), Default::default());
    let mut hint = Hint::new();
    hint.with_extension("m4a");

    let format_opts = FormatOptions {
        enable_gapless: true,
        ..Default::default()
    };
    let metadata_opts: MetadataOptions = Default::default();
    let probed = get_probe().format(&hint, mss, &format_opts, &metadata_opts)?;
    let mut format = probed.format;
    let track = format
        .default_track()
        .ok_or_else(|| anyhow::anyhow!("The YouTube stream did not include an audio track"))?;
    let track_id = track.id;
    let mut decoder = get_codecs().make(&track.codec_params, &DecoderOptions::default())?;
    let mut channels = None;
    let mut sample_rate = None;
    let mut samples = Vec::new();

    loop {
        let packet = match format.next_packet() {
            Ok(packet) => packet,
            Err(SymphoniaError::IoError(err))
                if err.kind() == std::io::ErrorKind::UnexpectedEof =>
            {
                break;
            }
            Err(err) => return Err(err.into()),
        };

        if packet.track_id() != track_id {
            continue;
        }

        match decoder.decode(&packet) {
            Ok(audio_buf) => {
                let spec = *audio_buf.spec();
                channels.get_or_insert(spec.channels.count() as u16);
                sample_rate.get_or_insert(spec.rate);
                let mut buf = SampleBuffer::<f32>::new(audio_buf.capacity() as u64, spec);
                buf.copy_interleaved_ref(audio_buf);
                samples.extend_from_slice(buf.samples());
            }
            Err(SymphoniaError::DecodeError(_)) => continue,
            Err(SymphoniaError::IoError(err))
                if err.kind() == std::io::ErrorKind::UnexpectedEof =>
            {
                break;
            }
            Err(SymphoniaError::ResetRequired) => {
                return Err(anyhow::anyhow!("The YouTube decoder requested a reset"));
            }
            Err(err) => return Err(err.into()),
        }
    }

    let channels = channels
        .ok_or_else(|| anyhow::anyhow!("The YouTube stream did not report any channels"))?;
    let sample_rate = sample_rate
        .ok_or_else(|| anyhow::anyhow!("The YouTube stream did not report a sample rate"))?;

    Ok((channels, sample_rate, samples))
}

fn sink_from_ffmpeg_stream(
    handle: &OutputStreamHandle,
    url: &str,
    headers: Vec<(String, String)>,
    duration: u64,
    start_at_secs: u64,
    fft_processor: Arc<Mutex<FftProcessor>>,
    visualizer_tx: Sender<Vec<f32>>,
    visualizer_enabled: Arc<Mutex<bool>>,
    volume: f32,
) -> anyhow::Result<(Sink, u64)> {
    let source = FfmpegPcmSource::new(url, &headers, duration, start_at_secs)?;
    sink_from_source(
        handle,
        source,
        duration,
        fft_processor,
        visualizer_tx,
        visualizer_enabled,
        volume,
    )
}

fn sink_from_m4a_bytes(
    handle: &OutputStreamHandle,
    bytes: Vec<u8>,
    fft_processor: Arc<Mutex<FftProcessor>>,
    visualizer_tx: Sender<Vec<f32>>,
    visualizer_enabled: Arc<Mutex<bool>>,
    volume: f32,
) -> anyhow::Result<(Sink, u64)> {
    let (channels, sample_rate, samples) = decode_m4a_bytes(bytes)?;
    let duration = if channels == 0 || sample_rate == 0 {
        0
    } else {
        samples.len() as u64 / channels as u64 / sample_rate as u64
    };
    sink_from_source(
        handle,
        SamplesBuffer::new(channels, sample_rate, samples),
        duration,
        fft_processor,
        visualizer_tx,
        visualizer_enabled,
        volume,
    )
}


#[allow(clippy::too_many_arguments)]
fn prepare_track_sink_at(
    handle: &OutputStreamHandle,
    track: &Track,
    sc_client: &Arc<Mutex<SoundCloudClient>>,
    fft_processor: Arc<Mutex<FftProcessor>>,
    visualizer_tx: Sender<Vec<f32>>,
    visualizer_enabled: Arc<Mutex<bool>>,
    volume: f32,
    start_at_secs: u64,
) -> anyhow::Result<(Sink, u64)> {
    if let Some(path) = track.path.as_ref() {
        let path_str = path.to_string_lossy().to_string();
        let (sink, duration) = sink_from_local_file(
            handle,
            &path_str,
            fft_processor,
            visualizer_tx,
            visualizer_enabled,
            volume,
        )?;

        if start_at_secs > 0 {
            sink.try_seek(Duration::from_secs(start_at_secs))
                .map_err(|err| {
                    anyhow::anyhow!("Seek failed after opening local file: {:?}", err)
                })?;
        }

        Ok((sink, duration))
    } else if track.is_sc() {
        sink_from_remote_track_at(
            handle,
            track,
            sc_client,
            fft_processor,
            visualizer_tx,
            visualizer_enabled,
            volume,
            start_at_secs,
        )
    } else {
        Err(anyhow::anyhow!("Playback is not available for this track"))
    }
}

fn audio_device_name(device: &rodio::cpal::Device) -> Option<String> {
    device
        .name()
        .ok()
        .map(|name| name.trim().to_string())
        .filter(|name| !name.is_empty())
}

fn list_output_device_names(host: &rodio::cpal::Host) -> Vec<String> {
    let mut names = Vec::new();

    if let Ok(devices) = host.output_devices() {
        for device in devices {
            if let Some(name) = audio_device_name(&device) {
                names.push(name);
            }
        }
    }

    names
}

fn open_output_stream_for_device(
    device: &rodio::cpal::Device,
) -> anyhow::Result<(OutputStream, OutputStreamHandle, String)> {
    let name = audio_device_name(device)
        .ok_or_else(|| anyhow::anyhow!("Could not determine the audio device name"))?;
    let (stream, handle) = OutputStream::try_from_device(device)
        .map_err(|err| anyhow::anyhow!("Could not open audio device {}: {}", name, err))?;
    Ok((stream, handle, name))
}

fn open_named_output_stream(
    host: &rodio::cpal::Host,
    device_name: &str,
) -> anyhow::Result<(OutputStream, OutputStreamHandle, String)> {
    let devices = host
        .output_devices()
        .map_err(|err| anyhow::anyhow!("Could not enumerate audio devices: {}", err))?;

    for device in devices {
        if audio_device_name(&device).as_deref() == Some(device_name) {
            return open_output_stream_for_device(&device);
        }
    }

    Err(anyhow::anyhow!(
        "Audio device {} is no longer available",
        device_name
    ))
}

fn open_default_output_stream(
    host: &rodio::cpal::Host,
) -> anyhow::Result<(OutputStream, OutputStreamHandle, String)> {
    let default_name = host
        .default_output_device()
        .and_then(|device| audio_device_name(&device));
    let mut last_error = None::<String>;

    if let Some(device) = host.default_output_device() {
        match open_output_stream_for_device(&device) {
            Ok(stream) => return Ok(stream),
            Err(err) => last_error = Some(err.to_string()),
        }
    }

    if let Ok(devices) = host.output_devices() {
        for device in devices {
            let Some(name) = audio_device_name(&device) else {
                continue;
            };
            if default_name.as_ref() == Some(&name) {
                continue;
            }

            match OutputStream::try_from_device(&device) {
                Ok((stream, handle)) => return Ok((stream, handle, name)),
                Err(err) => {
                    last_error = Some(format!("Could not open audio device {}: {}", name, err));
                }
            }
        }
    }

    Err(anyhow::anyhow!(
        "{}",
        last_error.unwrap_or_else(|| "No audio output device is available".to_string())
    ))
}

fn restore_playback_on_handle(
    handle: &OutputStreamHandle,
    current_track_id: &Option<String>,
    current_file_path: &Option<String>,
    core: &Core,
    sc_client: &Arc<Mutex<SoundCloudClient>>,
    fft_processor: Arc<Mutex<FftProcessor>>,
    visualizer_tx: Sender<Vec<f32>>,
    visualizer_enabled: Arc<Mutex<bool>>,
    volume: f32,
    start_at_secs: u64,
) -> anyhow::Result<Option<(Sink, u64)>> {
    if let Some(track_id) = current_track_id.as_deref() {
        let track = core
            .track(track_id)
            .ok_or_else(|| anyhow::anyhow!("The selected track is no longer available"))?;

        return prepare_track_sink_at(
            handle,
            &track,
            sc_client,
            fft_processor,
            visualizer_tx,
            visualizer_enabled,
            volume,
            start_at_secs,
        )
        .map(Some);
    }

    if let Some(path) = current_file_path.as_deref() {
        let (sink, duration) = sink_from_local_file(
            handle,
            path,
            fft_processor,
            visualizer_tx,
            visualizer_enabled,
            volume,
        )?;

        if start_at_secs > 0 {
            sink.try_seek(Duration::from_secs(start_at_secs))
                .map_err(|err| {
                    anyhow::anyhow!("Seek failed after reopening local file: {:?}", err)
                })?;
        }

        return Ok(Some((sink, duration)));
    }

    Ok(None)
}

struct RebuiltOutput {
    stream: OutputStream,
    handle: OutputStreamHandle,
    device_name: String,
    sink: Option<Sink>,
    duration: u64,
    restore_error: Option<String>,
}

#[allow(clippy::too_many_arguments)]
fn rebuild_output_stream(
    host: &rodio::cpal::Host,
    preferred_device_name: Option<&str>,
    allow_fallback_to_default: bool,
    core: &Core,
    sc_client: &Arc<Mutex<SoundCloudClient>>,
    current_track_id: &Option<String>,
    current_file_path: &Option<String>,
    saved_position: u64,
    was_playing: bool,
    fft_processor: Arc<Mutex<FftProcessor>>,
    visualizer_tx: Sender<Vec<f32>>,
    visualizer_enabled: Arc<Mutex<bool>>,
    volume: f32,
) -> anyhow::Result<RebuiltOutput> {
    let (stream, handle, device_name) = match preferred_device_name {
        Some(name) => match open_named_output_stream(host, name) {
            Ok(stream) => stream,
            Err(err) if allow_fallback_to_default => {
                let _ = err;
                open_default_output_stream(host)?
            }
            Err(err) => return Err(err),
        },
        None => open_default_output_stream(host)?,
    };

    let mut restore_error = None;
    let mut sink = None;
    let mut duration = 0;

    match restore_playback_on_handle(
        &handle,
        current_track_id,
        current_file_path,
        core,
        sc_client,
        fft_processor,
        visualizer_tx,
        visualizer_enabled,
        volume,
        saved_position,
    ) {
        Ok(Some((new_sink, new_duration))) => {
            if !was_playing {
                new_sink.pause();
            }

            duration = new_duration;
            sink = Some(new_sink);
        }
        Ok(None) => {}
        Err(err) => {
            restore_error = Some(err.to_string());
        }
    }

    Ok(RebuiltOutput {
        stream,
        handle,
        device_name,
        sink,
        duration,
        restore_error,
    })
}

fn fill_autoplay_queue(
    core: &Core,
    sc_client: &Arc<Mutex<SoundCloudClient>>,
    seed: &Track,
) -> bool {
    if !seed.is_playable_remote() {
        return false;
    }
    let queued = core.q_ids();
    if queued.len() >= AUTOPLAY_TARGET_QUEUE_LEN {
        return false;
    }

    let existing = core
        .q_ids()
        .into_iter()
        .chain(core.hist_ids())
        .chain(core.cur_id())
        .collect::<std::collections::HashSet<_>>();

    let mut client = match sc_client.lock() {
        Ok(client) => client.clone(),
        Err(_) => return false,
    };
    let Ok(results) = client.watch_next(seed, AUTOPLAY_FETCH_LIMIT) else {
        return false;
    };
    let needed = AUTOPLAY_TARGET_QUEUE_LEN.saturating_sub(queued.len());
    if needed == 0 {
        return false;
    }

    let picks = results
        .into_iter()
        .filter(|track| track.id != seed.id)
        .filter(|track| !existing.contains(&track.id))
        .filter(|track| track.is_playable_remote())
        .take(needed)
        .collect::<Vec<_>>();

    if picks.is_empty() {
        return false;
    }

    core.put_tracks(picks.clone());
    for track in picks {
        core.enqueue(track.id);
    }
    true
}

fn maybe_seed_autoplay_queue(
    core: &Core,
    sc_client: &Arc<Mutex<SoundCloudClient>>,
    track: &Track,
    autoplay: bool,
) {
    if !autoplay || !track.is_playable_remote() || core.q_ids().len() >= AUTOPLAY_REFILL_THRESHOLD {
        return;
    }

    let core = core.clone();
    let sc_client = Arc::clone(sc_client);
    let seed = track.clone();
    thread::spawn(move || {
        if fill_autoplay_queue(&core, &sc_client, &seed) {
            prefetch_next_remote_track(&core, &sc_client);
        }
    });
}

fn restore_target_is_remote(core: &Core, current_track_id: &Option<String>) -> bool {
    current_track_id
        .as_deref()
        .and_then(|id| core.track(id))
        .is_some_and(|track| track.is_sc())
}

struct AudioDriver {
    core: Core,
    sc_client: Arc<Mutex<SoundCloudClient>>,
    tx: Sender<PlaybackCommand>,
    position: Arc<Mutex<Option<(u64, u64, bool)>>>,
    autoplay_tx: Sender<bool>,
    repeat_tx: Sender<RepeatMode>,
    shuffle_tx: Sender<bool>,
    volume_tx: Sender<f32>,
    devices_tx: Sender<Vec<(String, bool)>>,
    msg_tx: Sender<String>,
    host: rodio::cpal::Host,
    stream: Option<OutputStream>,
    stream_handle: Option<OutputStreamHandle>,
    sink: Option<Sink>,
    fft_processor: Arc<Mutex<FftProcessor>>,
    visualizer_tx: Sender<Vec<f32>>,
    visualizer_enabled: Arc<Mutex<bool>>,
    discord_rpc: crate::discord_rpc::SharedDiscordRpc,
    media_session: Option<MediaSession>,
    volume: f32,
    last_device_check: Instant,
    state: PlayerState,
}

impl AudioDriver {
    fn next_poll_timeout(&self, now: Instant) -> Option<Duration> {
        const DEVICE_CHECK_INTERVAL: Duration = Duration::from_millis(750);
        const ACTIVE_POLL_INTERVAL: Duration = Duration::from_millis(200);

        let playing = self.sink.is_some() && !self.state.is_paused;
        if !playing && !self.state.waiting_for_output_recovery {
            return None;
        }
        let device_wait = DEVICE_CHECK_INTERVAL
            .saturating_sub(now.saturating_duration_since(self.last_device_check));
        if playing {
            Some(device_wait.min(ACTIVE_POLL_INTERVAL))
        } else {
            Some(device_wait)
        }
    }

    fn run(mut self, rx: Receiver<PlaybackCommand>) {
        self.autoplay_tx.send(self.state.autoplay).ok();
        self.repeat_tx.send(self.state.repeat_mode).ok();
        self.shuffle_tx.send(self.state.shuffle_enabled).ok();
        self.volume_tx.send(self.volume).ok();
        self.sync_status(Instant::now());

        loop {
            let now = Instant::now();
            let cmd = match self.next_poll_timeout(now) {
                None => match rx.recv() {
                    Ok(cmd) => Some(cmd),
                    Err(_) => break,
                },
                Some(wait) => match rx.recv_timeout(wait) {
                    Ok(cmd) => Some(cmd),
                    Err(mpsc::RecvTimeoutError::Timeout) => None,
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                },
            };

            if let Some(cmd) = cmd {
                if self.handle_command(cmd, Instant::now()) {
                    break;
                }
                self.sync_status(Instant::now());
                continue;
            }

            let tick_now = Instant::now();
            let sink_empty = self
                .sink
                .as_ref()
                .is_some_and(|s| !s.is_paused() && s.empty());
            let available_devices = if tick_now.saturating_duration_since(self.last_device_check)
                >= Duration::from_millis(750)
            {
                self.last_device_check = tick_now;
                Some(list_output_device_names(&self.host))
            } else {
                None
            };
            self.dispatch(Event::Tick {
                now: tick_now,
                sink_empty,
                available_devices,
            });
            self.sync_status(Instant::now());
        }
        self.apply_effect(Effect::ClearDiscord);
    }

    fn sync_status(&mut self, now: Instant) {
        let pos = self.state.position_at(now);
        let is_playing = self
            .sink
            .as_ref()
            .is_some_and(|s| !s.is_paused() && !s.empty());
        *self.position.lock().unwrap() = Some((pos, self.state.current_duration, is_playing));
        if let Some(session) = self.media_session.as_mut() {
            let track = self.core.cur_id().and_then(|id| self.core.track(&id));
            session.sync(track.as_ref(), pos, is_playing, self.volume);
        }
    }

    fn dispatch(&mut self, event: Event) {
        let effects = self.state.apply(event, &self.core);
        self.apply_effects(effects);
    }

    fn apply_effects(&mut self, effects: Vec<Effect>) {
        for effect in effects {
            self.apply_effect(effect);
        }
    }

    fn apply_effect(&mut self, effect: Effect) {
        match effect {
            Effect::Prepare { id, offset, paused, preserve_on_error } => {
                self.spawn_prepare(id, offset, paused, preserve_on_error)
            }
            Effect::PlaySink => {
                if let Some(ref s) = self.sink {
                    s.play();
                }
            }
            Effect::PauseSink => {
                if let Some(ref s) = self.sink {
                    s.pause();
                }
            }
            Effect::DropSink => self.sink = None,
            Effect::RestoreSink(position) => self.restore_sink(position, false, false),
            Effect::RestartInPlace(id) => {
                if !restart_sink_in_place(
                    &self.sink,
                    &mut self.state.elapsed_before_pause,
                    &mut self.state.playback_start,
                    &mut self.state.is_paused,
                ) {
                    self.dispatch(Event::PlayTrack(id, TrackStartMode::InQueue));
                }
            }
            Effect::SeedAutoplay { seed_id, sync } => {
                if let Some(seed) = self.core.track(&seed_id) {
                    if sync {
                        fill_autoplay_queue(&self.core, &self.sc_client, &seed);
                        let next = self.state.complete_advance(&self.core);
                        self.apply_effects(next);
                    } else {
                        maybe_seed_autoplay_queue(
                            &self.core,
                            &self.sc_client,
                            &seed,
                            self.state.autoplay,
                        );
                    }
                } else if sync {
                    let next = self.state.complete_advance(&self.core);
                    self.apply_effects(next);
                }
            }
            Effect::PrefetchNext => prefetch_next_remote_track(&self.core, &self.sc_client),
            Effect::RecoverOutput {
                previous_device,
                saved_pos,
                was_playing,
            } => self.rebuild_output(None, true, previous_device, saved_pos, was_playing),
            Effect::RetryOutputRestore => {
                self.restore_sink(self.state.elapsed_before_pause, self.state.is_paused, true)
            }
            Effect::UpdateDiscord(id) => {
                if let Some(track) = self.core.track(&id) {
                    if let Ok(mut rpc) = self.discord_rpc.lock() {
                        if let Some(rpc) = rpc.as_mut() {
                            rpc.update(&track.title, track.artist.as_deref());
                        }
                    }
                }
            }
            Effect::ClearDiscord => {
                if let Ok(mut rpc) = self.discord_rpc.lock() {
                    if let Some(rpc) = rpc.as_mut() {
                        rpc.clear();
                    }
                }
            }
            Effect::NotifyAutoplay(v) => {
                self.autoplay_tx.send(v).ok();
            }
            Effect::NotifyRepeat(v) => {
                self.repeat_tx.send(v).ok();
            }
            Effect::NotifyShuffle(v) => {
                self.shuffle_tx.send(v).ok();
            }
            Effect::Message(msg) => {
                self.msg_tx.send(msg).ok();
            }
        }
    }

    fn spawn_prepare(&self, id: String, offset: u64, paused: bool, preserve_on_error: bool) {
        let (Some(track), Some(handle)) = (self.core.track(&id), self.stream_handle.as_ref())
        else {
            return;
        };
        let tx = self.tx.clone();
        let sc_client = Arc::clone(&self.sc_client);
        let handle = handle.clone();
        let fft = self.fft_processor.clone();
        let vis_tx = self.visualizer_tx.clone();
        let vis_en = self.visualizer_enabled.clone();
        let volume = self.volume;
        thread::spawn(move || {
            let res = prepare_track_sink_at(
                &handle, &track, &sc_client, fft, vis_tx, vis_en, volume, offset,
            )
            .map(|(new_sink, duration)| {
                new_sink.pause();
                (new_sink, duration)
            })
            .map_err(|e| e.to_string());
            let _ = tx.send(PlaybackCommand::Prepared(
                res,
                track.id,
                offset,
                paused,
                preserve_on_error,
            ));
        });
    }

    fn restore_sink(&mut self, position: u64, paused: bool, retry: bool) {
        let Some(handle) = self.stream_handle.as_ref() else {
            return;
        };
        let cur_id = self.core.cur_id();
        match restore_playback_on_handle(
            handle,
            &cur_id,
            &self.state.current_file_path,
            &self.core,
            &self.sc_client,
            self.fft_processor.clone(),
            self.visualizer_tx.clone(),
            self.visualizer_enabled.clone(),
            self.volume,
            position,
        ) {
            Ok(Some((new_sink, duration))) => {
                if paused {
                    new_sink.pause();
                } else {
                    new_sink.play();
                }
                self.sink = Some(new_sink);
                self.state
                    .finish_remote_restore(duration, paused, Instant::now());
            }
            Ok(None) if retry => self.state.waiting_for_output_recovery = false,
            Ok(None) => {}
            Err(_) if retry => {}
            Err(err) => {
                self.msg_tx.send(err.to_string()).ok();
            }
        }
    }

    fn rebuild_output(
        &mut self,
        preferred_device: Option<&str>,
        allow_fallback: bool,
        previous_device_name: Option<String>,
        saved_position: u64,
        was_playing: bool,
    ) {
        self.sink = None;
        self.stream = None;
        self.stream_handle = None;
        let saved_track_id = self.core.cur_id();
        match rebuild_output_stream(
            &self.host,
            preferred_device,
            allow_fallback,
            &self.core,
            &self.sc_client,
            &saved_track_id,
            &self.state.current_file_path,
            saved_position,
            was_playing,
            self.fft_processor.clone(),
            self.visualizer_tx.clone(),
            self.visualizer_enabled.clone(),
            self.volume,
        ) {
            Ok(recovered) => {
                let device_name = recovered.device_name.clone();
                let restored_duration = recovered.sink.as_ref().map(|_| recovered.duration);
                self.stream = Some(recovered.stream);
                self.stream_handle = Some(recovered.handle);
                self.sink = recovered.sink;
                let still_remote = restore_target_is_remote(&self.core, &saved_track_id);
                self.state.finish_output_rebuild(
                    device_name.clone(),
                    restored_duration,
                    was_playing,
                    still_remote,
                    Instant::now(),
                );
                if allow_fallback {
                    let msg = match previous_device_name {
                        Some(old) if old == device_name => {
                            format!("audio output restored on {device_name}")
                        }
                        Some(old) => {
                            format!("audio device {old} disconnected, switched to {device_name}")
                        }
                        None => format!("audio output connected: {device_name}"),
                    };
                    self.msg_tx.send(msg).ok();
                }
                if let Some(err) = recovered.restore_error {
                    self.msg_tx.send(err).ok();
                }
            }
            Err(err) => {
                if allow_fallback {
                    if !self.state.waiting_for_output_recovery {
                        self.msg_tx
                            .send(format!(
                                "audio output unavailable; waiting for another device ({err})"
                            ))
                            .ok();
                        self.state.waiting_for_output_recovery = true;
                    }
                } else {
                    self.msg_tx.send(err.to_string()).ok();
                }
            }
        }
    }


    fn handle_play_file(&mut self, path: String) {
        let effects = self.state.reset_for_file(path.clone(), &self.core);
        self.apply_effects(effects);
        self.sink = None;
        let Some(handle) = self.stream_handle.as_ref() else {
            self.msg_tx
                .send("No audio output available; waiting for another device".to_string())
                .ok();
            return;
        };
        match sink_from_local_file(
            handle,
            &path,
            self.fft_processor.clone(),
            self.visualizer_tx.clone(),
            self.visualizer_enabled.clone(),
            self.volume,
        ) {
            Ok((new_sink, duration)) => {
                self.sink = Some(new_sink);
                self.state.has_sink = true;
                self.state.current_duration = duration;
                self.state.playback_start = Some(Instant::now());
            }
            Err(err) => {
                self.state.current_file_path = None;
                self.msg_tx.send(err.to_string()).ok();
            }
        }
    }

    fn handle_seek(&mut self, target: u64) {
        let new_pos = if self.state.current_duration > 0 {
            target.min(self.state.current_duration)
        } else {
            target
        };
        let cur_id = self.core.cur_id();
        if let Some(track) = cur_id.as_deref().and_then(|id| self.core.track(id)).filter(|t| t.is_sc()) {
            if self.stream_handle.is_none() {
                self.state.elapsed_before_pause = new_pos;
                self.state.playback_start = None;
                self.msg_tx
                    .send("No audio output available; waiting for another device".to_string())
                    .ok();
                return;
            }
            self.msg_tx.send("Seeking YouTube audio...".to_string()).ok();
            self.state.preparing_track_id = Some(track.id.clone());
            self.spawn_prepare(track.id, new_pos, self.state.is_paused, true);
            return;
        }
        if self.sink.is_none() {
            self.state.elapsed_before_pause = new_pos;
            self.state.playback_start = None;
            if self.stream_handle.is_none() {
                if self.state.has_restore_target(&self.core) {
                    self.msg_tx
                        .send("No audio output available; waiting for another device".to_string())
                        .ok();
                }
                return;
            }
            self.restore_sink(new_pos, self.state.is_paused, false);
            return;
        }
        if let Err(err) = seek_current_sink(
            &mut self.sink,
            self.stream_handle.as_ref(),
            &cur_id,
            &self.core,
            &self.sc_client,
            self.fft_processor.clone(),
            self.visualizer_tx.clone(),
            self.visualizer_enabled.clone(),
            self.volume,
            new_pos,
            &mut self.state.current_duration,
            &mut self.state.elapsed_before_pause,
            &mut self.state.playback_start,
            self.state.is_paused,
        ) {
            self.msg_tx.send(err.to_string()).ok();
        } else {
            self.state.has_sink = self.sink.is_some();
        }
    }

    fn handle_command(&mut self, cmd: PlaybackCommand, now: Instant) -> bool {
        match cmd {
            PlaybackCommand::PlayIndex(idx) => {
                if let Some(track) = self.core.track_at(idx) {
                    self.dispatch(Event::PlayTrack(track.id, TrackStartMode::Direct));
                }
            }
            PlaybackCommand::PlayTrack(id) => {
                self.dispatch(Event::PlayTrack(id, TrackStartMode::InQueue))
            }
            PlaybackCommand::PlayNow(id) => {
                self.dispatch(Event::PlayTrack(id, TrackStartMode::ClearQueue))
            }
            PlaybackCommand::PlayCollection {
                ids,
                start_index,
                kind,
            } => self.dispatch(Event::PlayCollection(ids, start_index, kind)),
            PlaybackCommand::PrefetchTrack(id) => {
                if self.core.cur_id().as_deref() != Some(id.as_str()) {
                    if let Some(track) = self.core.track(&id).filter(|t| t.is_sc()) {
                        let sc = Arc::clone(&self.sc_client);
                        thread::spawn(move || prefetch_remote_track_bytes(&sc, track));
                    }
                }
            }
            PlaybackCommand::PlayFile(path) => self.handle_play_file(path),
            PlaybackCommand::Pause => self.dispatch(Event::Pause(now)),
            PlaybackCommand::Resume | PlaybackCommand::TogglePause
                if self.state.is_paused =>
            {
                if let Some(name) = self.state.current_device_name.clone() {
                    if !list_output_device_names(&self.host).contains(&name) {
                        let (pos, _) = self.state.begin_output_rebuild(now, &self.core);
                        self.rebuild_output(None, true, Some(name), pos, true);
                        return false;
                    }
                }
                self.dispatch(Event::Resume(now));
            }
            PlaybackCommand::Resume => {}
            PlaybackCommand::TogglePause => self.dispatch(Event::TogglePause(now)),
            PlaybackCommand::Stop => self.dispatch(Event::Stop),
            PlaybackCommand::Enqueue(id) => self.core.enqueue(id),
            PlaybackCommand::EnqueueMany(ids) => {
                for id in ids {
                    self.core.enqueue(id);
                }
            }
            PlaybackCommand::ClearQueue => self.dispatch(Event::ClearQueue),
            PlaybackCommand::Next => self.dispatch(Event::Next),
            PlaybackCommand::Prev => self.dispatch(Event::Prev(now)),
            PlaybackCommand::VolumeUp => self.set_volume((self.volume + 0.1).min(1.0)),
            PlaybackCommand::VolumeDown => self.set_volume((self.volume - 0.1).max(0.0)),
            PlaybackCommand::SetVolume(v) => self.set_volume(v.clamp(0.0, 1.0)),
            PlaybackCommand::ToggleMute => {
                if let Some(ref s) = self.sink {
                    s.set_volume(if s.volume() > 0.0 { 0.0 } else { self.volume });
                }
            }
            PlaybackCommand::SkipForward(secs) => {
                self.handle_seek(self.state.position_at(now).saturating_add(secs));
            }
            PlaybackCommand::SkipBackward(secs) => {
                self.handle_seek(self.state.position_at(now).saturating_sub(secs));
            }
            PlaybackCommand::SeekTo(target) => self.handle_seek(target),
            PlaybackCommand::ToggleVisualizer => {
                let mut enabled = self.visualizer_enabled.lock().unwrap();
                *enabled = !*enabled;
            }
            PlaybackCommand::ToggleAutoplay => self.dispatch(Event::ToggleAutoplay),
            PlaybackCommand::SetAutoplay(enabled) => self.dispatch(Event::SetAutoplay(enabled)),
            PlaybackCommand::ToggleRepeat => self.dispatch(Event::ToggleRepeat),
            PlaybackCommand::ToggleShuffle => self.dispatch(Event::ToggleShuffle),
            PlaybackCommand::ListDevices => self.list_devices(),
            PlaybackCommand::SwitchDevice(name) => {
                let (saved_pos, was_playing) = self.state.begin_output_rebuild(now, &self.core);
                self.rebuild_output(Some(&name), false, None, saved_pos, was_playing);
            }
            PlaybackCommand::Prepared(res, id, offset, paused, preserve_on_error) => {
                if self.state.preparing_track_id.as_deref() == Some(id.as_str()) {
                    let result = match res {
                        Ok((new_sink, duration)) => {
                            self.sink = Some(new_sink);
                            Ok(duration)
                        }
                        Err(err) => Err(err),
                    };
                    self.dispatch(Event::Prepared {
                        id,
                        offset,
                        paused,
                        preserve_on_error,
                        result,
                        now,
                    });
                }
            }
            PlaybackCommand::Quit => return true,
        }
        false
    }

    fn set_volume(&mut self, volume: f32) {
        self.volume = volume;
        if let Some(ref s) = self.sink {
            s.set_volume(volume);
        }
        self.volume_tx.send(volume).ok();
    }

    fn list_devices(&self) {
        let mut devices = Vec::new();
        if let Ok(output_devices) = self.host.output_devices() {
            for device in output_devices {
                if let Ok(name) = device.name() {
                    let current = self.state.current_device_name.as_ref() == Some(&name);
                    devices.push((name, current));
                }
            }
        }
        devices.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        self.devices_tx.send(devices).ok();
    }
}

pub fn start_audio_thread(
    core: Core,
    sc_client: Arc<Mutex<SoundCloudClient>>,
    autoplay_initial: bool,
) -> PlaybackHandle {
    let (tx, rx) = mpsc::channel();
    let position = Arc::new(Mutex::new(None));
    let (autoplay_tx, autoplay_rx) = mpsc::channel();
    let (repeat_tx, repeat_rx) = mpsc::channel();
    let (shuffle_tx, shuffle_rx) = mpsc::channel();
    let (volume_tx, volume_rx) = mpsc::channel();
    let (visualizer_tx, visualizer_rx) = mpsc::channel();
    let (devices_tx, devices_rx) = mpsc::channel();
    let (msg_tx, msg_rx) = mpsc::channel();

    let driver_tx = tx.clone();
    let driver_pos = position.clone();
    thread::spawn(move || {
        let host = rodio::cpal::default_host();
        let (stream, stream_handle, device_name) = match open_default_output_stream(&host) {
            Ok((stream, handle, name)) => (Some(stream), Some(handle), Some(name)),
            Err(_) => (None, None, None),
        };
        let media_session = match MediaSession::new(driver_tx.clone()) {
            Ok(session) => session,
            Err(err) => {
                msg_tx
                    .send(format!("media controls unavailable: {err}"))
                    .ok();
                None
            }
        };
        let state = PlayerState::new(autoplay_initial, stream_handle.is_some(), device_name);
        AudioDriver {
            core,
            sc_client,
            tx: driver_tx,
            position: driver_pos,
            autoplay_tx,
            repeat_tx,
            shuffle_tx,
            volume_tx,
            devices_tx,
            msg_tx,
            host,
            stream,
            stream_handle,
            sink: None,
            fft_processor: Arc::new(Mutex::new(FftProcessor::new(2048))),
            visualizer_tx,
            visualizer_enabled: Arc::new(Mutex::new(false)),
            discord_rpc: crate::discord_rpc::init(),
            media_session,
            volume: 1.0,
            last_device_check: Instant::now(),
            state,
        }
        .run(rx);
    });

    PlaybackHandle {
        tx,
        position_rx: position,
        devices_rx,
        autoplay_rx,
        repeat_rx,
        shuffle_rx,
        volume_rx,
        visualizer_rx,
        msg_rx,
    }
}
