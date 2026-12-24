//! Audio extensions and their MIME types.
//!
//! This table is the single source for outbound audio attachments, speech
//! response formats, and HTTP delivery content types.

/// Supported audio file extensions and their MIME types.
pub const AUDIO_MEDIA_TYPES: &[(&str, &str)] = &[
    ("mp3", "audio/mpeg"),
    ("wav", "audio/wav"),
    ("ogg", "audio/ogg"),
    ("oga", "audio/ogg"),
    ("opus", "audio/ogg"),
    ("m4a", "audio/mp4"),
    ("aac", "audio/aac"),
    ("flac", "audio/flac"),
    ("webm", "audio/webm"),
];

/// Returns the `(extension, mime_type)` pair registered for `ext`, ignoring
/// ASCII case.
pub fn audio_format_for_extension(ext: &str) -> Option<(&'static str, &'static str)> {
    AUDIO_MEDIA_TYPES
        .iter()
        .find(|(known, _)| known.eq_ignore_ascii_case(ext))
        .copied()
}

/// Returns the MIME type registered for `ext`, ignoring ASCII case.
pub fn audio_mime_for_extension(ext: &str) -> Option<&'static str> {
    audio_format_for_extension(ext).map(|(_, mime_type)| mime_type)
}

/// Detects an audio format from its leading bytes.
///
/// Returns the `(extension, mime_type)` pair registered in
/// [`AUDIO_MEDIA_TYPES`] for formats identified by magic bytes. Containers
/// without a reliable signature here (for example MP4/M4A and WebM) return
/// `None`, leaving the caller to fall back to a configured format.
pub fn audio_format_for_bytes(bytes: &[u8]) -> Option<(&'static str, &'static str)> {
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WAVE" {
        return Some(("wav", "audio/wav"));
    }
    if bytes.starts_with(b"ID3") {
        return Some(("mp3", "audio/mpeg"));
    }
    if bytes.starts_with(b"OggS") {
        return Some(("ogg", "audio/ogg"));
    }
    if bytes.starts_with(b"fLaC") {
        return Some(("flac", "audio/flac"));
    }
    if bytes.len() >= 2 && bytes[0] == 0xFF {
        let second = bytes[1];
        // AAC ADTS uses a 12-bit sync whose layer bits are zero; it shares
        // the 0xFFFx prefix range with MPEG audio frame syncs and must not
        // be mistaken for MP3.
        if second & 0xF6 == 0xF0 {
            return Some(("aac", "audio/aac"));
        }
        let version = (second >> 3) & 0x03;
        let layer = (second >> 1) & 0x03;
        if second & 0xE0 == 0xE0 && version != 0b01 && layer != 0b00 {
            return Some(("mp3", "audio/mpeg"));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audio_mime_for_extension_matches_known_extensions_case_insensitively() {
        // Arrange / Act / Assert
        assert_eq!(audio_mime_for_extension("wav"), Some("audio/wav"));
        assert_eq!(audio_mime_for_extension("MP3"), Some("audio/mpeg"));
        assert_eq!(audio_mime_for_extension("opus"), Some("audio/ogg"));
        assert_eq!(audio_mime_for_extension("exe"), None);
        assert_eq!(audio_mime_for_extension(""), None);
    }

    #[test]
    fn audio_format_for_bytes_detects_container_signatures() {
        // Arrange / Act / Assert
        assert_eq!(
            audio_format_for_bytes(b"RIFF\x24\x00\x00\x00WAVEfmt "),
            Some(("wav", "audio/wav"))
        );
        assert_eq!(
            audio_format_for_bytes(b"ID3\x04\x00\x00\x00\x00\x00\x10"),
            Some(("mp3", "audio/mpeg"))
        );
        assert_eq!(
            audio_format_for_bytes(b"OggS\x00\x02\x00\x00"),
            Some(("ogg", "audio/ogg"))
        );
        assert_eq!(
            audio_format_for_bytes(b"fLaC\x00\x00\x00\x22"),
            Some(("flac", "audio/flac"))
        );
    }

    #[test]
    fn audio_format_for_bytes_detects_mpeg_audio_syncs() {
        // Arrange / Act / Assert: MPEG-1/2/2.5 Layer III frame syncs.
        for second in [0xFB, 0xF3, 0xF2, 0xFA] {
            assert_eq!(
                audio_format_for_bytes(&[0xFF, second, 0x00, 0x00]),
                Some(("mp3", "audio/mpeg")),
                "second byte {second:#04X}"
            );
        }
    }

    #[test]
    fn audio_format_for_bytes_does_not_mistake_adts_for_mp3() {
        // Arrange / Act / Assert: ADTS syncs (0xFFF1 / 0xFFF9) are AAC.
        for second in [0xF1, 0xF9] {
            assert_eq!(
                audio_format_for_bytes(&[0xFF, second, 0x50, 0x80]),
                Some(("aac", "audio/aac")),
                "second byte {second:#04X}"
            );
        }
    }

    #[test]
    fn audio_format_for_bytes_rejects_unknown_and_reserved_signatures() {
        // Arrange / Act / Assert
        assert_eq!(audio_format_for_bytes(b""), None);
        assert_eq!(audio_format_for_bytes(b"RIFF"), None);
        assert_eq!(audio_format_for_bytes(b"\x00\x01\x02\x03not audio"), None);
        // 0xFFE9 carries the reserved MPEG version bits 01.
        assert_eq!(audio_format_for_bytes(&[0xFF, 0xE9, 0x00, 0x00]), None);
    }
}
