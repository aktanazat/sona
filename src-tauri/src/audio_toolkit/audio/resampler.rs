use rubato::{FftFixedIn, Resampler};
use rustfft::num_traits::ToPrimitive;
use std::time::Duration;

const RESAMPLER_CHUNK_SIZE: usize = 1024;

pub struct FrameResampler {
    resampler: Option<FftFixedIn<f32>>,
    chunk_in: usize,
    in_buf: Vec<f32>,
    out_buf: Vec<f32>,
    frame_samples: usize,
    pending: Vec<f32>,
    in_hz: usize,
    out_hz: usize,
    /// Samples in and out of the inner resampler. `finish` uses the pair to
    /// work out how much real audio its delay line is still holding.
    in_count: usize,
    out_count: usize,
}

impl FrameResampler {
    pub fn new(in_hz: usize, out_hz: usize, frame_dur: Duration) -> Self {
        let frame_samples =
            f64_to_usize_saturating((usize_to_f64(out_hz) * frame_dur.as_secs_f64()).round());
        assert!(frame_samples > 0, "frame duration too short");

        let chunk_in = RESAMPLER_CHUNK_SIZE;
        let resampler = if in_hz == out_hz {
            None
        } else {
            // PANIC: construction intentionally rejects an invalid resampling configuration.
            let resampler = match FftFixedIn::<f32>::new(in_hz, out_hz, chunk_in, 1, 1) {
                Ok(resampler) => resampler,
                Err(error) => panic!("failed to create resampler: {error}"),
            };
            Some(resampler)
        };

        Self {
            out_buf: resampler
                .as_ref()
                .map_or_else(Vec::new, |r| vec![0.0; r.output_frames_max()]),
            resampler,
            chunk_in,
            in_buf: Vec::with_capacity(chunk_in),
            frame_samples,
            pending: Vec::with_capacity(frame_samples),
            in_hz,
            out_hz,
            in_count: 0,
            out_count: 0,
        }
    }

    pub fn push(&mut self, mut src: &[f32], mut emit: impl FnMut(&[f32])) {
        if self.resampler.is_none() {
            Self::emit_frames(self.frame_samples, &mut self.pending, src, &mut emit);
            return;
        }
        self.in_count += src.len();

        while !src.is_empty() {
            let space = self.chunk_in - self.in_buf.len();
            let take = space.min(src.len());
            self.in_buf.extend_from_slice(&src[..take]);
            src = &src[take..];

            if self.in_buf.len() == self.chunk_in {
                let Some(resampler) = self.resampler.as_mut() else {
                    unreachable!("resampler state cannot change during push");
                };
                if let Ok((_, count)) = resampler.process_into_buffer(
                    &[self.in_buf.as_slice()],
                    &mut [self.out_buf.as_mut_slice()],
                    None,
                ) {
                    self.out_count += count;
                    Self::emit_frames(
                        self.frame_samples,
                        &mut self.pending,
                        &self.out_buf[..count],
                        &mut emit,
                    );
                }
                self.in_buf.clear();
            }
        }
    }

    pub fn finish(&mut self, mut emit: impl FnMut(&[f32])) {
        self.flush_resampler(&mut emit);

        // Emit any remaining pending frame (padded with zeros)
        if !self.pending.is_empty() {
            self.pending.resize(self.frame_samples, 0.0);
            emit(&self.pending);
            self.pending.clear();
        }
    }

    /// Push the buffered input and the resampler's delay line out.
    ///
    /// `FftFixedIn` emits output that lags its input by `output_delay()`
    /// samples, so when a recording ends the last 10-30 ms of real audio is
    /// still inside it. Empty chunks release that audio; the expected output
    /// count trims the synthetic remainder that comes out with it.
    fn flush_resampler(&mut self, emit: &mut impl FnMut(&[f32])) {
        let Some(resampler) = self.resampler.as_mut() else {
            return;
        };

        if !self.in_buf.is_empty() {
            self.in_buf.resize(self.chunk_in, 0.0);
            if let Ok((_, count)) = resampler.process_into_buffer(
                &[self.in_buf.as_slice()],
                &mut [self.out_buf.as_mut_slice()],
                None,
            ) {
                self.out_count += count;
                Self::emit_frames(
                    self.frame_samples,
                    &mut self.pending,
                    &self.out_buf[..count],
                    emit,
                );
            }
            // Drop the consumed input: a full in_buf would satisfy the
            // next push()'s chunk check immediately, re-processing this
            // padded tail into the following recording.
            self.in_buf.clear();
        }

        if self.in_count > 0 {
            let expected = self.in_count * self.out_hz / self.in_hz + resampler.output_delay();
            self.in_buf.resize(self.chunk_in, 0.0);
            while self.out_count < expected {
                let Ok((_, count)) = resampler.process_into_buffer(
                    &[self.in_buf.as_slice()],
                    &mut [self.out_buf.as_mut_slice()],
                    None,
                ) else {
                    break;
                };
                let take = (expected - self.out_count).min(count);
                self.out_count += take;
                Self::emit_frames(
                    self.frame_samples,
                    &mut self.pending,
                    &self.out_buf[..take],
                    emit,
                );
            }
            self.in_buf.clear();
        }
    }

    /// Clear all internal buffers so the next `push()` starts from a clean state.
    ///
    /// Call this between recordings to prevent stale audio from the previous
    /// session leaking into the start of the next one via the FFT overlap buffers.
    pub fn reset(&mut self) {
        self.in_buf.clear();
        self.pending.clear();
        self.in_count = 0;
        self.out_count = 0;
        if let Some(ref mut resampler) = self.resampler {
            resampler.reset();
        }
    }

    fn emit_frames(
        frame_samples: usize,
        pending: &mut Vec<f32>,
        mut data: &[f32],
        emit: &mut impl FnMut(&[f32]),
    ) {
        while !data.is_empty() {
            if pending.is_empty() && data.len() >= frame_samples {
                let (frame, remaining) = data.split_at(frame_samples);
                emit(frame);
                data = remaining;
                continue;
            }
            let space = frame_samples - pending.len();
            let take = space.min(data.len());
            pending.extend_from_slice(&data[..take]);
            data = &data[take..];

            if pending.len() == frame_samples {
                emit(pending);
                pending.clear();
            }
        }
    }
}

fn usize_to_f64(value: usize) -> f64 {
    let Some(value) = value.to_f64() else {
        unreachable!("all supported usize values fit within the finite f64 range");
    };
    value
}

fn f64_to_usize_saturating(value: f64) -> usize {
    match value.to_usize() {
        Some(value) => value,
        None if value.is_nan() || value.is_sign_negative() => 0,
        None => usize::MAX,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn collect_output(resampler: &mut FrameResampler, input: &[f32]) -> Vec<f32> {
        let mut out = Vec::new();
        resampler.push(input, |frame| out.extend_from_slice(frame));
        out
    }

    #[test]
    fn reset_clears_in_buf_and_pending() {
        let mut r = FrameResampler::new(48000, 16000, Duration::from_millis(30));

        // Push less than one chunk (1024 samples) to leave data in in_buf
        let partial = vec![0.5f32; 500];
        let _ = collect_output(&mut r, &partial);

        r.reset();

        // Now push silence — should get only silence out, no remnants of 0.5
        let silence = vec![0.0f32; 4096];
        let out = collect_output(&mut r, &silence);

        let max_abs = out.iter().map(|s| s.abs()).fold(0.0f32, f32::max);
        assert!(
            max_abs < 0.01,
            "After reset, silence input should produce near-silence output, got max_abs={}",
            max_abs
        );
    }

    #[test]
    fn reset_clears_fft_overlap_buffers() {
        let mut r = FrameResampler::new(48000, 16000, Duration::from_millis(30));

        // Push a loud signal through the resampler (simulates recording 1).
        let loud = vec![0.5f32; 24_000];
        let _ = collect_output(&mut r, &loud);
        r.finish(|_| {});

        // Reset (simulates new recording starting)
        r.reset();

        // Push silence (simulates recording 2 starting with no speech)
        let silence = vec![0.0f32; 4096];
        let out = collect_output(&mut r, &silence);

        // The output should be near-zero. If the previous recording's tail
        // was not cleared, it would leak into this output.
        let max_abs = out.iter().map(|s| s.abs()).fold(0.0f32, f32::max);
        assert!(
            max_abs < 0.01,
            "FFT overlap should not leak after reset; got max_abs={} (expected near-zero)",
            max_abs
        );
    }

    #[test]
    fn reset_between_recordings_no_crosstalk() {
        let mut r = FrameResampler::new(48000, 16000, Duration::from_millis(30));

        // Recording 1: ascending ramp (distinctive pattern)
        let ramp: Vec<f32> = (0u16..48_000)
            .map(|sample| f32::from(sample) / 48_000.0)
            .collect(); // 1 second
        let out1 = collect_output(&mut r, &ramp);
        r.finish(|_| {});
        assert!(!out1.is_empty(), "Recording 1 should produce output");

        // Reset between recordings
        r.reset();

        // Recording 2: constant DC signal of -0.5
        let dc = vec![-0.5f32; 48000]; // 1 second
        let out2 = collect_output(&mut r, &dc);

        // After the resampler settles (skip first frame which may have transient),
        // all samples should be near -0.5, not contaminated by the ascending ramp.
        if out2.len() > 480 {
            // Skip first frame (480 samples at 16kHz/30ms), check the rest
            let tail = &out2[480..];
            for (i, &s) in tail.iter().enumerate() {
                assert!(
                    (s - (-0.5)).abs() < 0.05,
                    "Recording 2 sample {} = {} (expected ~-0.5); ramp leaked through",
                    i + 480,
                    s
                );
            }
        }
    }

    #[test]
    fn reset_passthrough_mode_clears_pending() {
        // When in_hz == out_hz, no rubato resampler is created (passthrough mode).
        // Reset should still clear the pending frame buffer.
        let mut r = FrameResampler::new(16000, 16000, Duration::from_millis(30));

        // Push partial frame (less than 480 samples) to leave data in pending
        let partial = vec![1.0f32; 200];
        let _ = collect_output(&mut r, &partial);

        r.reset();

        // Push silence
        let silence = vec![0.0f32; 960];
        let out = collect_output(&mut r, &silence);

        // First complete frame should be all zeros, not contain the 1.0 values
        if !out.is_empty() {
            let max_abs = out.iter().take(480).map(|s| s.abs()).fold(0.0f32, f32::max);
            assert!(
                max_abs < 0.001,
                "Passthrough mode: pending buffer should be cleared after reset, got max_abs={}",
                max_abs
            );
        }
    }

    /// Push silence ending in a 200-sample burst, then assert `finish()`
    /// recovers the burst and emits whole frames covering every input sample
    /// plus the resampler's reported delay.
    fn assert_tail_burst_flushed(in_hz: usize, input_len: usize) {
        let mut rs = FrameResampler::new(in_hz, 16000, Duration::from_millis(30));
        let mut input = vec![0.0f32; input_len];
        input[input_len - 200..].fill(0.5);

        let mut out = Vec::new();
        rs.push(&input, |frame| out.extend_from_slice(frame));
        rs.finish(|frame| out.extend_from_slice(frame));

        let max_abs = out.iter().map(|s| s.abs()).fold(0.0f32, f32::max);
        assert!(
            max_abs > 0.3,
            "tail burst was lost in the resampler, max_abs={max_abs}"
        );
        let real_out = input_len * 16000 / in_hz;
        assert_eq!(out.len() % 480, 0, "output must be whole 30ms frames");
        assert!(
            out.len() >= real_out,
            "flush emitted {} samples for {real_out} of real audio",
            out.len()
        );
    }

    #[test]
    fn finish_flushes_resampler_delay() {
        // Exact chunks leave in_buf empty, so the burst survives only if the
        // delay line is drained.
        assert_tail_burst_flushed(48000, 4 * RESAMPLER_CHUNK_SIZE);
    }

    #[test]
    fn finish_flushes_resampler_delay_44100() {
        // The internal FFT input size (1323) exceeds the 1024-sample chunk, so
        // the drain has to survive a round that produces nothing.
        assert_tail_burst_flushed(44100, 4 * RESAMPLER_CHUNK_SIZE);
    }

    #[test]
    fn finish_flushes_unaligned_tail() {
        // Ends mid-chunk: the partial-chunk path and the delay drain together.
        assert_tail_burst_flushed(48000, 4 * RESAMPLER_CHUNK_SIZE + 300);
    }

    #[test]
    fn finish_does_not_leak_tail_into_next_session() {
        // 48kHz -> 16kHz, 30ms frames (480 output samples per frame).
        let mut rs = FrameResampler::new(48000, 16000, Duration::from_millis(30));

        // Leave a partial chunk buffered, then end the session.
        rs.push(&[0.5f32; 100], |_| {});
        rs.finish(|_| {});

        // One fresh chunk yields ~341 output samples — below one frame, so
        // nothing should be emitted yet. If finish() left its padded tail in
        // in_buf, that tail is re-processed first, the output crosses the
        // 480-sample frame boundary, and a stale frame is emitted here.
        let mut emitted = 0usize;
        rs.push(&[0.25f32; RESAMPLER_CHUNK_SIZE], |frame| {
            emitted += frame.len()
        });
        assert_eq!(
            emitted, 0,
            "stale resampler tail from finish() leaked into the next session"
        );
    }
}
