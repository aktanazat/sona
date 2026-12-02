//! The meeting's recording as one AAC file, mixed the way review playback
//! mixes it, with silence where nothing was captured so transcript times
//! still land on the right second.

use std::fs::{self, File};
use std::io::Cursor;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::process::Command;

use super::content::{AudioSegment, AudioTimeline, PageAudio};
use super::{Code, SharedPagesError};
use crate::meeting::store::{MeetingStore, StoreError};
use crate::meeting::types::{MeetingReviewSnapshot, MeetingSessionId};

const AFCONVERT: &str = "/usr/bin/afconvert";
const SAMPLE_RATE: u32 = 16_000;
const NS_PER_SECOND: u64 = 1_000_000_000;
const GAP_NS: u64 = 45 * NS_PER_SECOND;
fn frame_ns() -> u64 { NS_PER_SECOND / u64::from(SAMPLE_RATE) }
fn segment_frames() -> u64 { GAP_NS / frame_ns() }
pub(crate) const PART_BYTES: usize = 24 * 1024 * 1024;
const MAX_PARTS: usize = 64;
pub(crate) const MIME: &str = "audio/mp4";

/// Lossless PCM avoids padding at either edge of the reviewed interval.
pub(super) fn moment(
    store: &MeetingStore,
    review: &MeetingReviewSnapshot,
    window: Range<u64>,
) -> Result<(PageAudio, Vec<u8>), SharedPagesError> {
    let latest = review
        .tracks
        .iter()
        .filter(|track| track.durable_record_count > 0)
        .filter_map(|track| track.last_offset_ns)
        .max()
        .filter(|latest| *latest > window.start)
        .ok_or_else(unavailable)?;
    if review.session.audio_purged_at_utc_ms.is_some() {
        return Err(unavailable());
    }
    let samples = |ns| u128::from(ns) * u128::from(SAMPLE_RATE) / u128::from(NS_PER_SECOND);
    let span = window.end - window.start;
    let frames = samples(span);
    if frames == 0 {
        return Err(unavailable());
    }
    let wav_bytes = frames * 2 + 44;
    if wav_bytes >= u128::from(super::MAX_TREE_BYTES) {
        return Err(SharedPagesError::new(
            Code::TooLarge,
            "The clip is larger than the share site can hold.",
        ));
    }
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(usize::try_from(wav_bytes).map_err(|_| failed())?)
        .map_err(|_| failed())?;
    let mut wav = Cursor::new(bytes);
    let mut writer = hound::WavWriter::new(
        &mut wav,
        hound::WavSpec {
            channels: 1,
            sample_rate: SAMPLE_RATE,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        },
    )
    .map_err(|_| failed())?;
    let mut start = window.start;
    let mut recorded = false;
    while start < window.end {
        let end = if start < latest {
            window.end.min(latest).min(start.saturating_add(GAP_NS))
        } else {
            window.end
        };
        let expected = samples(end - window.start) - samples(start - window.start);
        let mut written = 0;
        if start < latest {
            match store.mix_conversation_audio(
                review.session.session_id,
                None,
                Some(start),
                Some(end),
            ) {
                Ok(clip) => {
                    if clip.start_offset_ns != start || clip.end_offset_ns != end {
                        return Err(unavailable());
                    }
                    let pcm = clip.pcm();
                    written = u128::try_from(pcm.len()).map_err(|_| unavailable())?;
                    if written > expected {
                        return Err(unavailable());
                    }
                    for sample in pcm {
                        writer.write_sample(sample).map_err(|_| failed())?;
                    }
                    recorded = true;
                }
                Err(StoreError::NotFound) => {}
                Err(_) => return Err(unavailable()),
            }
        }
        for _ in written..expected {
            writer.write_sample(0_i16).map_err(|_| failed())?;
        }
        start = end;
    }
    if !recorded {
        return Err(unavailable());
    }
    writer.finalize().map_err(|_| failed())?;
    let bytes = wav.into_inner();
    let description = PageAudio {
        r#type: "audio/wav".to_owned(),
        parts: u32::try_from(bytes.len().div_ceil(PART_BYTES)).map_err(|_| failed())?,
        bytes: u64::try_from(bytes.len()).map_err(|_| failed())?,
        duration_s: span.div_ceil(NS_PER_SECOND),
        segments: None,
    };
    Ok((description, bytes))
}

/// Writes the meeting's recording to `dest` as AAC in an MPEG-4 container.
pub(crate) fn export(
    store: &MeetingStore,
    review: &MeetingReviewSnapshot,
    dest: &Path,
) -> Result<(), SharedPagesError> {
    let frames = recording_frames(review)?;
    let scratch = tempfile::tempdir().map_err(|_| failed())?;
    let wav = scratch.path().join("input.wav");
    write_wav(store, review.session.session_id, 0..frames, &wav)?;
    convert(&wav, dest, "m4af")
}

fn recording_frames(review: &MeetingReviewSnapshot) -> Result<u64, SharedPagesError> {
    review
        .tracks
        .iter()
        .filter(|track| track.durable_record_count > 0)
        .filter_map(|track| track.last_offset_ns)
        .max()
        .map(|end| end / frame_ns())
        .filter(|frames| *frames != 0)
        .ok_or_else(unavailable)
}

pub(super) fn has_segments(review: &MeetingReviewSnapshot) -> bool {
    recording_frames(review).is_ok_and(|frames| frames > segment_frames())
}

pub(super) fn segments(
    store: &MeetingStore,
    review: &MeetingReviewSnapshot,
    mut seal_part: impl FnMut(u64, u64, &[u8]) -> Result<(), SharedPagesError>,
) -> Result<PageAudio, SharedPagesError> {
    let frames = recording_frames(review)?;
    let stride = segment_frames();
    let total = frames.div_ceil(stride);
    let scratch = tempfile::tempdir().map_err(|_| failed())?;
    let wav = scratch.path().join("input.wav");
    let encoded = scratch.path().join("clip.mp4");
    let mut parts = Vec::new();
    let mut bytes = 0;
    for index in 0..total {
        let start_frame = index * stride;
        let end = frames.min(start_frame + stride);
        write_wav(store, review.session.session_id, start_frame..end, &wav)?;
        // The generic MP4 muxer writes a standard edit list, unlike the
        // Apple M4A muxer whose AAC priming some readers cannot trim.
        convert(&wav, &encoded, "mp4f")?;
        let part_len = fs::metadata(&encoded).map_err(|_| failed())?.len();
        if part_len == 0 || part_len > u64::try_from(PART_BYTES).map_err(|_| failed())? {
            return Err(failed());
        }
        let part = fs::read(&encoded).map_err(|_| failed())?;
        seal_part(index, total, &part)?;
        bytes += part_len;
        if bytes > super::MAX_TREE_BYTES {
            return Err(SharedPagesError::new(Code::TooLarge, "The recording is larger than the share site can hold."));
        }
        parts.push(AudioSegment { start_frame, frames: end - start_frame, bytes: part_len });
    }
    Ok(PageAudio {
        r#type: MIME.to_owned(),
        parts: u32::try_from(total).map_err(|_| failed())?,
        bytes,
        duration_s: frames.div_ceil(u64::from(SAMPLE_RATE)),
        segments: Some(AudioTimeline { sample_rate: SAMPLE_RATE, parts }),
    })
}

fn write_wav(
    store: &MeetingStore,
    session_id: MeetingSessionId,
    frames: Range<u64>,
    path: &Path,
) -> Result<(), SharedPagesError> {
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: SAMPLE_RATE,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut writer = hound::WavWriter::create(path, spec).map_err(|_| failed())?;
    let mut start = frames.start;
    while start < frames.end {
        let end = frames.end.min(start + segment_frames());
        let from_ns = start * frame_ns();
        let through_ns = end * frame_ns();
        let clip = store
            .mix_share_audio(session_id, from_ns, through_ns)
            .map_err(|_| unavailable())?;
        if clip.start_offset_ns != from_ns || clip.end_offset_ns != through_ns {
            return Err(unavailable());
        }
        for sample in clip.pcm() {
            writer.write_sample(sample).map_err(|_| failed())?;
        }
        start = end;
    }
    writer.finalize().map_err(|_| failed())
}

fn convert(wav: &Path, dest: &Path, container: &str) -> Result<(), SharedPagesError> {
    let partial = dest.with_extension(if container == "mp4f" { "partial.mp4" } else { "partial.m4a" });
    let status = Command::new(AFCONVERT)
        .args(["-f", container, "-d", "aac", "-b", "48000", "-c", "1"])
        .arg(wav)
        .arg(&partial)
        .status()
        .map_err(|_| unavailable())?;
    if !status.success() {
        let _ = fs::remove_file(&partial);
        return Err(unavailable());
    }
    fs::rename(&partial, dest).map_err(|_| failed())
}

/// The page's description of the recording at `path`.
pub(crate) fn describe(
    path: &Path,
    fallback_duration_s: Option<u64>,
) -> Result<PageAudio, SharedPagesError> {
    let bytes = fs::metadata(path).map_err(|_| unavailable())?.len();
    if bytes == 0 {
        return Err(unavailable());
    }
    let parts = usize::try_from(bytes).map_or(usize::MAX, |bytes| bytes.div_ceil(PART_BYTES));
    if parts > MAX_PARTS {
        return Err(SharedPagesError::new(
            Code::TooLarge,
            "The recording is larger than 64 parts of 24 MiB.",
        ));
    }
    Ok(PageAudio {
        r#type: MIME.to_owned(),
        parts: u32::try_from(parts).unwrap_or(u32::MAX),
        bytes,
        duration_s: duration_s(path).or(fallback_duration_s).unwrap_or(0),
        segments: None,
    })
}

/// Opens the recording that will be split into `PART_BYTES` parts.
pub(super) fn open(
    path: &Path,
    fallback_duration_s: Option<u64>,
) -> Result<(PageAudio, File), SharedPagesError> {
    let audio = describe(path, fallback_duration_s)?;
    let file = File::open(path).map_err(|_| unavailable())?;
    if file.metadata().map_err(|_| unavailable())?.len() != audio.bytes {
        return Err(unavailable());
    }
    Ok((audio, file))
}

fn duration_s(path: &Path) -> Option<u64> {
    use symphonia::core::formats::FormatOptions;
    use symphonia::core::io::{MediaSourceStream, MediaSourceStreamOptions};
    use symphonia::core::meta::MetadataOptions;
    use symphonia::core::probe::Hint;

    let file = File::open(path).ok()?;
    let source = MediaSourceStream::new(Box::new(file), MediaSourceStreamOptions::default());
    let mut hint = Hint::new();
    hint.with_extension("m4a");
    let probed = symphonia::default::get_probe()
        .format(
            &hint,
            source,
            &FormatOptions::default(),
            &MetadataOptions::default(),
        )
        .ok()?;
    let track = probed.format.default_track()?;
    let frames = track.codec_params.n_frames?;
    let rate = u64::from(track.codec_params.sample_rate?);
    (rate > 0).then(|| (frames + rate / 2) / rate)
}

/// Where a draft keeps its exported recording.
pub(crate) fn draft_audio_path(draft_dir: &Path) -> PathBuf {
    draft_dir.join("audio.m4a")
}

pub(super) fn generated_audio_path(draft_dir: &Path, revision: u64) -> PathBuf {
    draft_dir.join(format!("recording-{revision}.m4a"))
}

fn unavailable() -> SharedPagesError {
    SharedPagesError::new(
        Code::AudioUnavailable,
        "The recording is not available to share.",
    )
}

fn failed() -> SharedPagesError {
    SharedPagesError::new(Code::Failed, "The recording could not be written.")
}
