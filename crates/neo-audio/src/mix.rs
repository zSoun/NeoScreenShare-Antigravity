/// Mixa múltiplos buffers PCM stereo float32 do mesmo tamanho aplicando soft-limiter.
pub fn mix_stereo_buffers(sources: &[&[f32]], out: &mut [f32]) {
    out.fill(0.0);
    for src in sources {
        let n = out.len().min(src.len());
        for i in 0..n {
            out[i] += src[i];
        }
    }
    for sample in out.iter_mut() {
        // Soft-clipping suave para evitar distorção dura quando vários apps tocam juntos
        if *sample > 1.0 || *sample < -1.0 {
            *sample = sample.tanh();
        }
    }
}

/// Converte PCM float32 com `src_channels` e `src_rate` para estéreo 48 kHz por interpolação linear.
pub fn convert_to_stereo_48k(
    input: &[f32],
    src_channels: u16,
    src_rate: u32,
    out: &mut Vec<f32>,
) {
    if input.is_empty() || src_channels == 0 || src_rate == 0 {
        return;
    }
    let ch = src_channels as usize;
    let in_frames = input.len() / ch;
    if in_frames == 0 {
        return;
    }

    if src_rate == 48_000 {
        out.reserve(in_frames * 2);
        for frame in 0..in_frames {
            let base = frame * ch;
            let l = input[base];
            let r = if ch >= 2 { input[base + 1] } else { l };
            out.push(l);
            out.push(r);
        }
        return;
    }

    let ratio = src_rate as f64 / 48_000.0;
    let out_frames = ((in_frames as f64) / ratio).round().max(1.0) as usize;
    out.reserve(out_frames * 2);

    for i in 0..out_frames {
        let pos = (i as f64) * ratio;
        let idx0 = (pos.floor() as usize).min(in_frames - 1);
        let idx1 = (idx0 + 1).min(in_frames - 1);
        let frac = (pos - idx0 as f64) as f32;

        let l0 = input[idx0 * ch];
        let r0 = if ch >= 2 { input[idx0 * ch + 1] } else { l0 };
        let l1 = input[idx1 * ch];
        let r1 = if ch >= 2 { input[idx1 * ch + 1] } else { l1 };

        out.push(l0 + (l1 - l0) * frac);
        out.push(r0 + (r1 - r0) * frac);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mixer_sums_and_soft_clips() {
        let a = [0.8f32, -0.8, 0.25, 0.25];
        let b = [0.8f32, -0.8, 0.25, 0.25];
        let mut out = [0.0f32; 4];
        mix_stereo_buffers(&[&a, &b], &mut out);
        assert!(out[0] > 0.9 && out[0] <= 1.0);
        assert!(out[1] < -0.9 && out[1] >= -1.0);
        assert!((out[2] - 0.5).abs() < 1e-6);
    }

    #[test]
    fn resampler_handles_mono_44100_to_stereo_48000() {
        let input = vec![0.5f32; 441];
        let mut out = Vec::new();
        convert_to_stereo_48k(&input, 1, 44_100, &mut out);
        assert_eq!(out.len(), 480 * 2);
        assert!((out[0] - 0.5).abs() < 1e-5);
        assert!((out[1] - 0.5).abs() < 1e-5);
    }
}
