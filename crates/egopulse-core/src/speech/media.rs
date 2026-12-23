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

/// Returns the MIME type registered for `ext`, ignoring ASCII case.
pub fn audio_mime_for_extension(ext: &str) -> Option<&'static str> {
    AUDIO_MEDIA_TYPES
        .iter()
        .find(|(known, _)| known.eq_ignore_ascii_case(ext))
        .map(|(_, mime_type)| *mime_type)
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
}
