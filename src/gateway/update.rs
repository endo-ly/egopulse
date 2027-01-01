//! Self-update from GitHub releases.

use std::ffi::OsStr;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::Value;
use sha2::{Digest, Sha256};

use super::{GatewayError, UserService, current_exe, home_dir, io_error, parent_dir, unit_path};

const BINARY_NAME: &str = "egopulse";
const VERSION: &str = env!("CARGO_PKG_VERSION");
/// Release this binary was built for. Absent in local builds.
const RELEASE_TAG: Option<&str> = option_env!("EGOPULSE_RELEASE_TAG");
const REPOSITORY_URL: &str = env!("CARGO_PKG_REPOSITORY");
const CHECKSUM_MANIFEST: &str = "SHA256SUMS.txt";
const MAX_DOWNLOAD_BYTES: u64 = 256 * 1024 * 1024;
const MAX_CHECKSUM_MANIFEST_BYTES: u64 = 1024 * 1024;

/// Replaces the installed binary with the latest GitHub release and restarts the
/// service when it is installed.
///
/// # Errors
///
/// Returns an error when the binary is not a user-local install, or when the
/// release cannot be fetched, verified, or installed.
pub(crate) async fn run_update() -> Result<(), GatewayError> {
    println!("Current version: {VERSION}");
    if let Some(release_tag) = RELEASE_TAG {
        println!("Current release: {release_tag}");
    }

    let client = reqwest::Client::builder()
        .user_agent(format!("egopulse/{VERSION}"))
        .timeout(Duration::from_secs(120))
        .build()
        .map_err(|source| GatewayError::HttpClientBuild { source })?;
    let installed = updatable_binary()?;

    print!("Checking for updates... ");
    let release = Release::fetch_latest(&client).await?;
    if RELEASE_TAG == Some(release.tag.as_str()) {
        println!("already up to date.");
        return Ok(());
    }
    println!("found {}", release.tag);

    let archive = release.download(&client).await?;
    let staging = tempfile::tempdir().map_err(|source| GatewayError::TempDirFailed { source })?;
    eprint!("  Extracting binary... ");
    let binary = extract_binary(&archive, staging.path())?;
    eprintln!("done");
    replace_binary(&binary, &installed)?;

    println!("Restarting service...");
    if unit_path()?.exists() {
        UserService::from_current_environment().restart()?;
        println!("egopulse service restarted");
    } else {
        println!("Service not installed, skipping restart");
    }
    println!("Update completed: {VERSION} -> {}", release.tag);
    Ok(())
}

/// Path of the running binary, provided it is the one the install script puts in
/// the user's home: anything else belongs to a package manager or a build tree.
fn updatable_binary() -> Result<PathBuf, GatewayError> {
    let expected = home_dir()?.join(".local/bin").join(BINARY_NAME);
    let metadata = match fs::symlink_metadata(&expected) {
        Ok(metadata) => metadata,
        Err(source) => return Err(GatewayError::SelfUpdateInstallMissing { expected, source }),
    };
    if metadata.is_symlink() {
        return Err(GatewayError::SelfUpdateSymlink { expected });
    }

    let current = current_exe()?;
    let current = current.canonicalize().unwrap_or(current);
    if current == expected {
        Ok(current)
    } else {
        Err(GatewayError::SelfUpdateWrongInstall { expected, current })
    }
}

/// A published GitHub release.
struct Release {
    tag: String,
    assets: Vec<Value>,
}

impl Release {
    async fn fetch_latest(client: &reqwest::Client) -> Result<Self, GatewayError> {
        let repository = REPOSITORY_URL.trim_start_matches("https://github.com/");
        let url = format!("https://api.github.com/repos/{repository}/releases/latest");
        let release: Value = client
            .get(url)
            .send()
            .await
            .map_err(|source| GatewayError::ReleaseFetchFailed { source })?
            .error_for_status()
            .map_err(|source| GatewayError::ReleaseHttpFailed { source })?
            .json()
            .await
            .map_err(|source| GatewayError::ReleaseParseFailed { source })?;

        let missing = |field| GatewayError::ReleaseFieldMissing { field };
        let tag = release["tag_name"].as_str().ok_or(missing("tag_name"))?;
        let assets = release["assets"].as_array().ok_or(missing("assets"))?;
        Ok(Self {
            tag: tag.to_string(),
            assets: assets.clone(),
        })
    }

    /// Downloads the archive for this platform and verifies its checksum.
    async fn download(&self, client: &reqwest::Client) -> Result<Vec<u8>, GatewayError> {
        let target = target_triple();
        let archive_url = self
            .asset_url(|name| name.contains(&target) && name.ends_with(".tar.gz"))
            .ok_or_else(|| GatewayError::ReleaseAssetMissing {
                target: target.clone(),
                release_tag: self.tag.clone(),
            })?;
        let manifest_url = self
            .asset_url(|name| name == CHECKSUM_MANIFEST)
            .ok_or_else(|| GatewayError::ChecksumManifestMissing {
                release_tag: self.tag.clone(),
            })?;

        let archive = download_with_progress(client, archive_url).await?;
        eprint!("  Verifying checksum... ");
        let manifest = fetch_checksum_manifest(client, manifest_url).await?;
        let archive_name = archive_url
            .rsplit('/')
            .next()
            .filter(|name| !name.is_empty())
            .ok_or_else(|| GatewayError::ArchiveNameMissing {
                url: archive_url.to_string(),
            })?;
        verify_checksum(&archive, archive_name, &manifest)?;
        eprintln!("ok");
        Ok(archive)
    }

    fn asset_url(&self, matches: impl Fn(&str) -> bool) -> Option<&str> {
        self.assets
            .iter()
            .filter(|asset| asset["name"].as_str().is_some_and(&matches))
            .find_map(|asset| asset["browser_download_url"].as_str())
    }
}

/// Target triple of this platform as it appears in release asset names.
fn target_triple() -> String {
    let (arch, os) = (std::env::consts::ARCH, std::env::consts::OS);
    match os {
        "linux" => format!("{arch}-unknown-linux-gnu"),
        "macos" => format!("{arch}-apple-darwin"),
        _ => format!("{arch}-{os}"),
    }
}

async fn download_with_progress(
    client: &reqwest::Client,
    url: &str,
) -> Result<Vec<u8>, GatewayError> {
    download_with_progress_limit(client, url, MAX_DOWNLOAD_BYTES).await
}

async fn download_with_progress_limit(
    client: &reqwest::Client,
    url: &str,
    max_bytes: u64,
) -> Result<Vec<u8>, GatewayError> {
    const PERCENT_STEP: u64 = 5;

    let failed = |source| GatewayError::DownloadFailed { source };
    let mut response = client
        .get(url)
        .send()
        .await
        .map_err(failed)?
        .error_for_status()
        .map_err(|source| GatewayError::DownloadHttpFailed { source })?;

    let total = response.content_length().filter(|total| *total > 0);
    if let Some(total) = total
        && total > max_bytes
    {
        return Err(GatewayError::DownloadTooLarge {
            size: total,
            max_bytes,
        });
    }
    let mut bytes = Vec::new();
    let mut reported = 0;
    while let Some(chunk) = response.chunk().await.map_err(failed)? {
        let downloaded = (bytes.len() as u64).checked_add(chunk.len() as u64).ok_or(
            GatewayError::DownloadTooLarge {
                size: u64::MAX,
                max_bytes,
            },
        )?;
        if downloaded > max_bytes {
            return Err(GatewayError::DownloadTooLarge {
                size: downloaded,
                max_bytes,
            });
        }
        bytes.extend_from_slice(&chunk);
        match total {
            Some(total) => {
                let percent = downloaded * 100 / total;
                if percent < reported + PERCENT_STEP && percent < 100 {
                    continue;
                }
                reported = percent;
                let (downloaded, total) = (format_bytes(downloaded), format_bytes(total));
                eprint!("\r  {downloaded} / {total} ({percent}%)  ");
            }
            None => eprint!("\r  {} downloaded  ", format_bytes(downloaded)),
        }
        let _ = io::stderr().flush();
    }
    eprintln!();
    Ok(bytes)
}

async fn fetch_checksum_manifest(
    client: &reqwest::Client,
    url: &str,
) -> Result<String, GatewayError> {
    fetch_checksum_manifest_limit(client, url, MAX_CHECKSUM_MANIFEST_BYTES).await
}

async fn fetch_checksum_manifest_limit(
    client: &reqwest::Client,
    url: &str,
    max_bytes: u64,
) -> Result<String, GatewayError> {
    let mut response = client
        .get(url)
        .send()
        .await
        .map_err(|source| GatewayError::ChecksumFetchFailed { source })?
        .error_for_status()
        .map_err(|source| GatewayError::ChecksumHttpFailed { source })?;

    if let Some(total) = response.content_length().filter(|total| *total > 0)
        && total > max_bytes
    {
        return Err(GatewayError::DownloadTooLarge {
            size: total,
            max_bytes,
        });
    }

    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|source| GatewayError::ChecksumReadFailed { source })?
    {
        let downloaded = (bytes.len() as u64).checked_add(chunk.len() as u64).ok_or(
            GatewayError::DownloadTooLarge {
                size: u64::MAX,
                max_bytes,
            },
        )?;
        if downloaded > max_bytes {
            return Err(GatewayError::DownloadTooLarge {
                size: downloaded,
                max_bytes,
            });
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

fn verify_checksum(archive: &[u8], name: &str, manifest: &str) -> Result<(), GatewayError> {
    let expected = manifest
        .lines()
        .filter_map(parse_checksum_line)
        .find_map(|(digest, file)| (file == name).then_some(digest))
        .ok_or_else(|| GatewayError::ChecksumEntryMissing {
            archive_name: name.to_string(),
        })?;

    let actual = Sha256::digest(archive)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>();
    if actual.eq_ignore_ascii_case(expected) {
        return Ok(());
    }
    Err(GatewayError::ChecksumMismatch {
        archive_name: name.to_string(),
        expected: expected.to_string(),
        actual,
    })
}

/// Splits a `sha256sum` output line into its digest and bare file name.
fn parse_checksum_line(line: &str) -> Option<(&str, &str)> {
    let mut fields = line.split_whitespace();
    let digest = fields
        .next()
        .filter(|digest| digest.len() == 64 && digest.chars().all(|c| c.is_ascii_hexdigit()))?;
    let file = fields.next()?.trim_start_matches('*');
    Some((digest, file.strip_prefix("./").unwrap_or(file)))
}

/// Unpacks the EgoPulse binary, wherever the archive keeps it, into `dir`.
fn extract_binary(archive: &[u8], dir: &Path) -> Result<PathBuf, GatewayError> {
    let read_failed = |source| GatewayError::ArchiveReadFailed { source };

    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(archive));
    for entry in archive.entries().map_err(read_failed)? {
        let mut entry = entry.map_err(read_failed)?;
        let path = entry
            .path()
            .map_err(|source| GatewayError::ArchiveEntryPathFailed { source })?;
        if path.file_name() == Some(OsStr::new(BINARY_NAME))
            && entry.header().entry_type().is_file()
        {
            let binary = dir.join(BINARY_NAME);
            entry
                .unpack(&binary)
                .map_err(|source| GatewayError::ArchiveUnpackFailed { source })?;
            return Ok(binary);
        }
    }
    Err(GatewayError::ArchiveBinaryMissing)
}

/// Swaps `installed` for `new_binary`, keeping the old one as `.egopulse.old`.
fn replace_binary(new_binary: &Path, installed: &Path) -> Result<(), GatewayError> {
    let dir = parent_dir(installed, "current binary")?;
    let suffix = unique_suffix();
    // Staged next to the target: a rename is only atomic within one filesystem.
    let staged = dir.join(format!(".egopulse.new-{suffix}"));
    let backup = dir.join(".egopulse.old");

    if let Err(error) = stage_binary(new_binary, &staged) {
        let _ = fs::remove_file(&staged);
        return Err(error);
    }

    #[cfg(unix)]
    {
        let backup_tmp = dir.join(format!(".egopulse.old-{suffix}"));
        if let Err(error) = back_up_installed(installed, &backup_tmp, &backup) {
            let _ = fs::remove_file(&backup_tmp);
            let _ = fs::remove_file(&staged);
            return Err(error);
        }
        if let Err(source) = fs::rename(&staged, installed) {
            let _ = fs::remove_file(&staged);
            return Err(io_error("replace binary", installed)(source));
        }
        Ok(())
    }

    #[cfg(not(unix))]
    {
        if let Err(source) = fs::rename(installed, &backup) {
            let _ = fs::remove_file(&staged);
            return Err(io_error("move current binary aside", installed)(source));
        }
        let Err(install) = fs::rename(&staged, installed) else {
            return Ok(());
        };
        let _ = fs::remove_file(&staged);
        Err(match fs::rename(&backup, installed) {
            Ok(()) => GatewayError::BinaryInstallRolledBack { source: install },
            Err(rollback) => GatewayError::BinaryInstallRollbackFailed { install, rollback },
        })
    }
}

/// Random suffix that makes sibling staging files unique.
fn unique_suffix() -> String {
    format!("{:032x}", rand::random::<u128>())
}

fn stage_binary(new_binary: &Path, staged: &Path) -> Result<(), GatewayError> {
    let mut source = fs::File::open(new_binary).map_err(io_error("open new binary", new_binary))?;
    let mut file = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(staged)
        .map_err(io_error("create staged binary", staged))?;
    io::copy(&mut source, &mut file).map_err(io_error("copy new binary", staged))?;
    file.sync_all()
        .map_err(io_error("sync staged binary", staged))?;
    drop(file);
    make_executable(staged).map_err(io_error("set permissions", staged))
}

#[cfg(unix)]
fn back_up_installed(
    installed: &Path,
    backup_tmp: &Path,
    backup: &Path,
) -> Result<(), GatewayError> {
    if fs::hard_link(installed, backup_tmp).is_err() {
        let mut source =
            fs::File::open(installed).map_err(io_error("open current binary", installed))?;
        let mut dest = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(backup_tmp)
            .map_err(io_error("back up current binary", backup_tmp))?;
        io::copy(&mut source, &mut dest).map_err(io_error("back up current binary", backup_tmp))?;
        dest.sync_all()
            .map_err(io_error("back up current binary", backup_tmp))?;
        drop(dest);
        make_executable(backup_tmp).map_err(io_error("set backup permissions", backup_tmp))?;
    }
    fs::rename(backup_tmp, backup).map_err(io_error("replace binary backup", backup))
}

#[cfg(unix)]
fn make_executable(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o755))
}

#[cfg(not(unix))]
fn make_executable(_path: &Path) -> io::Result<()> {
    Ok(())
}

fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * KB;
    match bytes as f64 {
        size if size >= MB => format!("{:.1} MB", size / MB),
        size if size >= KB => format!("{:.0} KB", size / KB),
        _ => format!("{bytes} B"),
    }
}

#[cfg(test)]
mod tests {
    use egopulse_core::error::ClassifiedError;
    use serde_json::json;

    use super::*;

    #[test]
    fn asset_url_skips_other_files_of_the_release() {
        let asset = |name: &str| json!({"name": name, "browser_download_url": format!("https://host/{name}")});
        let release = Release {
            tag: "v1".to_string(),
            assets: vec![asset("egopulse-x86.zip"), asset("egopulse-x86.tar.gz")],
        };

        let url = |suffix: &str| release.asset_url(|name| name.ends_with(suffix));

        assert_eq!(url(".tar.gz"), Some("https://host/egopulse-x86.tar.gz"));
        assert_eq!(url(".txt"), None);
    }

    #[test]
    fn checksum_is_looked_up_by_archive_name() {
        let archive = b"archive";
        let digest = Sha256::digest(archive)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>();
        let other = "0".repeat(64);
        let manifest = format!("{other}  other.tar.gz\n{digest} *./egopulse.tar.gz\n");
        let error_code = |name| {
            verify_checksum(archive, name, &manifest)
                .map_err(|error| error.error_code())
                .err()
        };

        assert_eq!(error_code("egopulse.tar.gz"), None);
        assert_eq!(
            error_code("other.tar.gz"),
            Some("gateway_checksum_mismatch")
        );
        assert_eq!(
            error_code("absent.tar.gz"),
            Some("gateway_checksum_entry_missing")
        );
    }

    #[test]
    fn checksum_accepts_uppercase_manifest_digest() {
        // Arrange
        let archive = b"archive";
        let digest = Sha256::digest(archive)
            .iter()
            .map(|b| format!("{b:02X}"))
            .collect::<String>();
        let manifest = format!("{digest}  egopulse.tar.gz\n");

        // Act
        let result = verify_checksum(archive, "egopulse.tar.gz", &manifest);

        // Assert
        assert!(result.is_ok());
    }

    #[test]
    fn download_rejects_content_length_over_limit() {
        // Arrange
        let body = vec![0u8; 32];

        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime")
            .block_on(async {
                let server = wiremock::MockServer::start().await;
                wiremock::Mock::given(wiremock::matchers::path("/archive"))
                    .respond_with(wiremock::ResponseTemplate::new(200).set_body_bytes(body))
                    .mount(&server)
                    .await;
                let client = reqwest::Client::new();

                // Act
                let result =
                    download_with_progress_limit(&client, &format!("{}/archive", server.uri()), 16)
                        .await;

                // Assert
                assert!(matches!(
                    result,
                    Err(GatewayError::DownloadTooLarge { max_bytes: 16, .. })
                ));
            });
    }

    #[test]
    fn download_rejects_streaming_body_over_limit_without_content_length() {
        // Arrange
        let body = [b'x'; 32];

        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime")
            .block_on(async {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};

                let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                    .await
                    .expect("bind");
                let addr = listener.local_addr().expect("addr");
                let server = tokio::spawn(async move {
                    let (mut stream, _) = listener.accept().await.expect("accept");
                    let mut request = vec![0u8; 1024];
                    let _ = stream.read(&mut request).await;
                    let headers = "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n";
                    stream.write_all(headers.as_bytes()).await.expect("headers");
                    for chunk in body.chunks(8) {
                        let size = format!("{:x}\r\n", chunk.len());
                        stream.write_all(size.as_bytes()).await.expect("size");
                        stream.write_all(chunk).await.expect("chunk");
                        stream.write_all(b"\r\n").await.expect("crlf");
                    }
                    stream.write_all(b"0\r\n\r\n").await.expect("end");
                });
                let client = reqwest::Client::new();

                // Act
                let result =
                    download_with_progress_limit(&client, &format!("http://{addr}/archive"), 16)
                        .await;
                let _ = server.await;

                // Assert
                assert!(matches!(
                    result,
                    Err(GatewayError::DownloadTooLarge { max_bytes: 16, .. })
                ));
            });
    }

    #[test]
    fn checksum_manifest_rejects_oversized_response() {
        // Arrange
        let body = "a".repeat(64);

        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime")
            .block_on(async {
                let server = wiremock::MockServer::start().await;
                wiremock::Mock::given(wiremock::matchers::path("/SHA256SUMS.txt"))
                    .respond_with(wiremock::ResponseTemplate::new(200).set_body_string(body))
                    .mount(&server)
                    .await;
                let client = reqwest::Client::new();

                // Act
                let result = fetch_checksum_manifest_limit(
                    &client,
                    &format!("{}/SHA256SUMS.txt", server.uri()),
                    32,
                )
                .await;

                // Assert
                assert!(matches!(
                    result,
                    Err(GatewayError::DownloadTooLarge { max_bytes: 32, .. })
                ));
            });
    }

    fn tar_gz(files: &[(&str, &str)]) -> Vec<u8> {
        let encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        let mut archive = tar::Builder::new(encoder);
        for (path, content) in files {
            let mut header = tar::Header::new_gnu();
            header.set_size(content.len() as u64);
            header.set_mode(0o755);
            archive
                .append_data(&mut header, path, content.as_bytes())
                .expect("append file");
        }
        let encoder = archive.into_inner().expect("finish tar");
        encoder.finish().expect("finish gzip")
    }

    #[test]
    fn binary_is_extracted_from_any_directory_of_the_archive() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let archive = tar_gz(&[("release/README.md", "docs"), ("release/egopulse", "new")]);

        // Act
        let binary = extract_binary(&archive, dir.path()).expect("extract");
        let missing = extract_binary(&tar_gz(&[("README.md", "docs")]), dir.path());

        // Assert
        assert_eq!(fs::read_to_string(binary).expect("read binary"), "new");
        assert!(matches!(missing, Err(GatewayError::ArchiveBinaryMissing)));
    }

    fn stray_temp_files(dir: &Path) -> Vec<String> {
        fs::read_dir(dir)
            .expect("read dir")
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with(".egopulse.new") || name.starts_with(".egopulse.old-"))
            .collect()
    }

    #[test]
    fn replaced_binary_is_kept_as_a_backup() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let new_binary = dir.path().join("download");
        let installed = dir.path().join(BINARY_NAME);
        fs::write(&new_binary, "new").expect("write new");
        fs::write(&installed, "old").expect("write old");

        // Act
        replace_binary(&new_binary, &installed).expect("replace");

        // Assert
        let content = |name: &str| fs::read_to_string(dir.path().join(name)).expect(name);
        assert_eq!(content(BINARY_NAME), "new");
        assert_eq!(content(".egopulse.old"), "old");
        assert!(stray_temp_files(dir.path()).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn replaced_binary_backup_hard_links_the_previous_binary() {
        use std::os::unix::fs::MetadataExt;

        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let new_binary = dir.path().join("download");
        let installed = dir.path().join(BINARY_NAME);
        fs::write(&new_binary, "new").expect("write new");
        fs::write(&installed, "old").expect("write old");
        let old_inode = fs::metadata(&installed).expect("metadata").ino();

        // Act
        replace_binary(&new_binary, &installed).expect("replace");

        // Assert
        let backup_inode = fs::metadata(dir.path().join(".egopulse.old"))
            .expect("backup metadata")
            .ino();
        assert_eq!(backup_inode, old_inode);
    }

    #[test]
    fn replace_binary_overwrites_a_stale_backup() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let new_binary = dir.path().join("download");
        let installed = dir.path().join(BINARY_NAME);
        let backup = dir.path().join(".egopulse.old");
        fs::write(&new_binary, "new").expect("write new");
        fs::write(&installed, "current").expect("write old");
        fs::write(&backup, "stale").expect("write stale backup");

        // Act
        replace_binary(&new_binary, &installed).expect("replace");

        // Assert
        assert_eq!(fs::read_to_string(&installed).expect("read"), "new");
        assert_eq!(fs::read_to_string(&backup).expect("read"), "current");
        assert!(stray_temp_files(dir.path()).is_empty());
    }

    #[test]
    fn replace_binary_preserves_backup_when_backup_creation_fails() {
        // Arrange: there is no installed binary to back up, but an older
        // backup from a previous update exists.
        let dir = tempfile::tempdir().expect("tempdir");
        let new_binary = dir.path().join("download");
        let installed = dir.path().join(BINARY_NAME);
        let backup = dir.path().join(".egopulse.old");
        fs::write(&new_binary, "new").expect("write new");
        fs::write(&backup, "existing").expect("write existing backup");

        // Act
        let result = replace_binary(&new_binary, &installed);

        // Assert
        assert!(result.is_err());
        assert_eq!(
            fs::read_to_string(&backup).expect("read backup"),
            "existing"
        );
        assert!(!installed.exists());
        assert!(stray_temp_files(dir.path()).is_empty());
    }

    #[test]
    fn replace_binary_preserves_backup_when_it_cannot_be_overwritten() {
        // Arrange: `.egopulse.old` is a non-empty directory, so replacing it
        // with the new backup fails.
        let dir = tempfile::tempdir().expect("tempdir");
        let new_binary = dir.path().join("download");
        let installed = dir.path().join(BINARY_NAME);
        let backup = dir.path().join(".egopulse.old");
        fs::write(&new_binary, "new").expect("write new");
        fs::write(&installed, "current").expect("write current");
        fs::create_dir(&backup).expect("create backup dir");
        fs::write(backup.join("keep"), "keep").expect("write backup content");

        // Act
        let result = replace_binary(&new_binary, &installed);

        // Assert
        assert!(result.is_err());
        assert_eq!(
            fs::read_to_string(&installed).expect("read installed"),
            "current"
        );
        assert_eq!(
            fs::read_to_string(backup.join("keep")).expect("read backup content"),
            "keep"
        );
        assert!(stray_temp_files(dir.path()).is_empty());
    }

    #[test]
    fn byte_counts_use_the_largest_fitting_unit() {
        for (bytes, expected) in [(1_023, "1023 B"), (2_048, "2 KB"), (1_572_864, "1.5 MB")] {
            assert_eq!(format_bytes(bytes), expected);
        }
    }
}
