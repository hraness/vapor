use std::{fs::OpenOptions, io::Read, path::Path};

const MAX_BYTES: usize = 4 * 1024 * 1024;

pub(crate) fn read_file(path: &Path) -> Result<Vec<u8>, String> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = options.open(path).map_err(|e| e.to_string())?;
    let metadata = file.metadata().map_err(|e| e.to_string())?;
    if !metadata.is_file() || metadata.len() > MAX_BYTES as u64 {
        return Err("Choose a regular media file of at most 4 MiB".into());
    }
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    file.take(MAX_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() > MAX_BYTES {
        return Err("Media exceeds 4 MiB".into());
    }
    Ok(bytes)
}

pub(crate) fn payload(bytes: &[u8]) -> Result<(&'static str, &[u8]), String> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") || bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        return Ok(("image", bytes));
    }
    let error = "Expected a PNG, JPEG or 16 kHz, 16-bit mono PCM WAV of 0.1 to 30 seconds";
    if bytes.get(..4) != Some(b"RIFF") || bytes.get(8..12) != Some(b"WAVE") {
        return Err(error.into());
    }
    fn u32le(bytes: &[u8]) -> usize {
        u32::from_le_bytes(bytes.try_into().unwrap()) as usize
    }
    if u32le(&bytes[4..8]) != bytes.len() - 8 {
        return Err(error.into());
    }
    let mut remaining = &bytes[12..];
    let mut format_seen = false;
    let mut audio = None;
    while !remaining.is_empty() {
        let header = remaining.get(..8).ok_or(error)?;
        let len = u32le(&header[4..8]);
        let body = remaining
            .get(8..)
            .and_then(|rest| rest.get(..len))
            .ok_or(error)?;
        match &header[..4] {
            b"fmt " => {
                // PCM, one channel, 16 kHz, 32,000 bytes/s, two-byte frames, 16 bits.
                const MONO_16KHZ_PCM16: &[u8] =
                    &[1, 0, 1, 0, 128, 62, 0, 0, 0, 125, 0, 0, 2, 0, 16, 0];
                if format_seen || body.get(..16) != Some(MONO_16KHZ_PCM16) {
                    return Err(error.into());
                }
                format_seen = true;
            }
            b"data"
                if audio.is_some() || !(3200..=960000).contains(&len) || !len.is_multiple_of(2) =>
            {
                return Err(error.into());
            }
            b"data" => audio = Some(body),
            _ => {}
        }
        remaining = &remaining[8 + len..];
        if !len.is_multiple_of(2) {
            remaining = remaining.get(1..).ok_or(error)?;
        }
    }
    if !format_seen {
        return Err(error.into());
    }
    Ok(("pcm_s16le_mono_16000", audio.ok_or(error)?))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reads_padded_wave_chunks_and_rejects_wrong_rate_or_truncation() {
        let mut chunks =
            b"JUNK\x01\0\0\0x\0fmt \x10\0\0\0\x01\0\x01\0\x80\x3e\0\0\0\x7d\0\0\x02\0\x10\0data"
                .to_vec();
        chunks.extend_from_slice(&3200_u32.to_le_bytes());
        chunks.resize(chunks.len() + 3200, 0);
        let mut wav = b"RIFF".to_vec();
        wav.extend_from_slice(&((chunks.len() + 4) as u32).to_le_bytes());
        wav.extend_from_slice(b"WAVE");
        wav.extend_from_slice(&chunks);
        let (format, audio) = payload(&wav).unwrap();
        assert_eq!(format, "pcm_s16le_mono_16000");
        assert_eq!(audio.len(), 3200);
        assert!(payload(&wav[..wav.len() - 1]).is_err());
        wav[34] = 0;
        assert!(payload(&wav).is_err());
        assert!(payload(b"RIFF").is_err());
    }
}
