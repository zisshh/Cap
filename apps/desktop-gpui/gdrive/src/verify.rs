use std::{
    fs,
    io::{self, Read},
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, SystemTime},
};

use md5::{Digest, Md5};

use crate::{
    DriveError, DriveShare, Endpoints, LinkVisibility, TokenSource,
    api::{self, DriveHttp, with_token},
    share::{ms_since_epoch, source_name},
    sidecar::{self, Sidecar},
};

pub const HASH_BUFFER: usize = 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalFingerprint {
    pub size: u64,
    pub modified_ms: i64,
    pub md5_hex: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerifyOptions {
    pub checksum_attempts: u32,
    pub checksum_wait: Duration,
}

impl Default for VerifyOptions {
    fn default() -> Self {
        Self {
            checksum_attempts: 3,
            checksum_wait: Duration::from_secs(2),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UploadProof {
    pub file_id: String,
    pub source: String,
    pub local: LocalFingerprint,
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum VerifyError {
    #[error("the link is not public")]
    NotPublic,
    #[error("the upload record on this Mac is missing")]
    SidecarMissing,
    #[error("the upload record on this Mac does not match the upload ({0})")]
    SidecarMismatch(&'static str),
    #[error("the local file could not be read: {0}")]
    LocalUnreadable(String),
    #[error("the local file changed after it was uploaded")]
    LocalChanged,
    #[error("the file is not on Google Drive")]
    RemoteMissing,
    #[error("the file is in the Google Drive trash")]
    RemoteTrashed,
    #[error("Google Drive reports {remote:?} bytes, the local file has {local}")]
    SizeMismatch { local: u64, remote: Option<u64> },
    #[error("Google Drive did not report a checksum")]
    ChecksumMissing,
    #[error("the checksum on Google Drive does not match the local file")]
    ChecksumMismatch,
    #[error("cancelled")]
    Cancelled,
    #[error(transparent)]
    Drive(#[from] DriveError),
}

pub fn md5_hex(bytes: &[u8]) -> String {
    hex(&Md5::digest(bytes))
}

pub fn md5_file(path: &Path, cancel: &AtomicBool) -> Result<LocalFingerprint, VerifyError> {
    let mut hashing = Hashing::open(path)?;
    loop {
        if cancel.load(Ordering::SeqCst) {
            return Err(VerifyError::Cancelled);
        }
        if hashing.step()? {
            break;
        }
    }
    hashing.finish(path)
}

pub fn check_sidecar(
    sidecar: &Sidecar,
    share: &DriveShare,
    source: &str,
    size: u64,
    modified_ms: i64,
) -> Result<(), VerifyError> {
    let mismatch =
        if share.file_id.is_empty() || sidecar.file_id.as_deref() != Some(share.file_id.as_str()) {
            Some("file_id")
        } else if !sidecar.public {
            Some("public")
        } else if sidecar.web_view_link.as_deref() != Some(share.web_view_link.as_str()) {
            Some("link")
        } else if sidecar.session_uri.is_some() {
            Some("session")
        } else if sidecar.last_error.is_some() {
            Some("last_error")
        } else if sidecar.source != source {
            Some("source")
        } else {
            None
        };
    if let Some(field) = mismatch {
        return Err(VerifyError::SidecarMismatch(field));
    }
    if !sidecar::matches_source(sidecar, source, size, modified_ms) {
        return Err(VerifyError::LocalChanged);
    }
    if sidecar.offset != size {
        return Err(VerifyError::SidecarMismatch("offset"));
    }
    Ok(())
}

pub struct VerifyRequest<'a> {
    pub sidecar_dir: &'a Path,
    pub file: &'a Path,
    pub share: &'a DriveShare,
    pub options: VerifyOptions,
}

pub async fn verify_upload<T: TokenSource>(
    http: &DriveHttp,
    endpoints: &Endpoints,
    tokens: &T,
    request: VerifyRequest<'_>,
    cancel: &AtomicBool,
) -> Result<UploadProof, VerifyError> {
    let VerifyRequest {
        sidecar_dir,
        file,
        share,
        options,
    } = request;
    if share.visibility != LinkVisibility::Public {
        return Err(VerifyError::NotPublic);
    }
    let saved = sidecar::load(sidecar_dir).ok_or(VerifyError::SidecarMissing)?;
    let source = source_name(file, sidecar_dir);
    let uploaded = stat(file)?;
    let uploaded_ms = ms_since_epoch(uploaded.modified);
    check_sidecar(&saved, share, &source, uploaded.size, uploaded_ms)?;
    let local = hash(file, cancel).await?;
    if local.size != uploaded.size || local.modified_ms != uploaded_ms {
        return Err(VerifyError::LocalChanged);
    }
    let checksum =
        remote_checksum(http, endpoints, tokens, share, &local, &options, cancel).await?;
    if !checksum.eq_ignore_ascii_case(&local.md5_hex) {
        return Err(VerifyError::ChecksumMismatch);
    }
    if stat(file)? != uploaded {
        return Err(VerifyError::LocalChanged);
    }
    Ok(UploadProof {
        file_id: share.file_id.clone(),
        source,
        local,
    })
}

async fn remote_checksum<T: TokenSource>(
    http: &DriveHttp,
    endpoints: &Endpoints,
    tokens: &T,
    share: &DriveShare,
    local: &LocalFingerprint,
    options: &VerifyOptions,
    cancel: &AtomicBool,
) -> Result<String, VerifyError> {
    let file_id = share.file_id.as_str();
    let attempts = options.checksum_attempts.max(1);
    let mut attempt = 0;
    loop {
        if cancel.load(Ordering::SeqCst) {
            return Err(VerifyError::Cancelled);
        }
        attempt += 1;
        let record = with_token(tokens, |token| async move {
            api::file_record(http, endpoints, &token, file_id).await
        })
        .await?
        .ok_or(VerifyError::RemoteMissing)?;
        if record.id != file_id {
            return Err(VerifyError::Drive(DriveError::Protocol(
                "Google Drive answered with a different file".into(),
            )));
        }
        if record.trashed {
            return Err(VerifyError::RemoteTrashed);
        }
        if record.size != Some(local.size) {
            return Err(VerifyError::SizeMismatch {
                local: local.size,
                remote: record.size,
            });
        }
        match record.md5_checksum {
            Some(checksum) => return Ok(checksum),
            None if attempt >= attempts => return Err(VerifyError::ChecksumMissing),
            None => {
                if !options.checksum_wait.is_zero() {
                    tokio::time::sleep(options.checksum_wait).await;
                }
            }
        }
    }
}

async fn hash(file: &Path, cancel: &AtomicBool) -> Result<LocalFingerprint, VerifyError> {
    let path = file.to_path_buf();
    let opening = path.clone();
    let mut hashing = blocking(move || Hashing::open(&opening)).await?;
    loop {
        if cancel.load(Ordering::SeqCst) {
            return Err(VerifyError::Cancelled);
        }
        let (back, done) = blocking(move || {
            let done = hashing.step()?;
            Ok((hashing, done))
        })
        .await?;
        hashing = back;
        if done {
            break;
        }
    }
    blocking(move || hashing.finish(&path)).await
}

async fn blocking<R, F>(work: F) -> Result<R, VerifyError>
where
    R: Send + 'static,
    F: FnOnce() -> Result<R, VerifyError> + Send + 'static,
{
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|error| VerifyError::LocalUnreadable(error.to_string()))?
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Stat {
    size: u64,
    modified: SystemTime,
}

fn unreadable(error: io::Error) -> VerifyError {
    VerifyError::LocalUnreadable(error.to_string())
}

fn stat(path: &Path) -> Result<Stat, VerifyError> {
    let meta = fs::metadata(path).map_err(unreadable)?;
    if !meta.is_file() {
        return Err(VerifyError::LocalUnreadable(format!(
            "{} is not a file",
            path.display()
        )));
    }
    Ok(Stat {
        size: meta.len(),
        modified: meta.modified().map_err(unreadable)?,
    })
}

struct Hashing {
    file: fs::File,
    md5: Md5,
    buffer: Vec<u8>,
    read: u64,
    before: Stat,
}

impl Hashing {
    fn open(path: &Path) -> Result<Self, VerifyError> {
        let before = stat(path)?;
        let file = fs::File::open(path).map_err(unreadable)?;
        Ok(Self {
            file,
            md5: Md5::new(),
            buffer: vec![0; HASH_BUFFER],
            read: 0,
            before,
        })
    }

    fn step(&mut self) -> Result<bool, VerifyError> {
        loop {
            match self.file.read(&mut self.buffer) {
                Ok(0) => return Ok(true),
                Ok(n) => {
                    self.md5.update(&self.buffer[..n]);
                    self.read += n as u64;
                    return Ok(false);
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(unreadable(error)),
            }
        }
    }

    fn finish(self, path: &Path) -> Result<LocalFingerprint, VerifyError> {
        let after = stat(path)?;
        if after != self.before || self.read != self.before.size {
            return Err(VerifyError::LocalChanged);
        }
        Ok(LocalFingerprint {
            size: self.read,
            modified_ms: ms_since_epoch(self.before.modified),
            md5_hex: hex(&self.md5.finalize()),
        })
    }
}

fn hex(digest: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        out.push(char::from(DIGITS[usize::from(byte >> 4)]));
        out.push(char::from(DIGITS[usize::from(byte & 0x0f)]));
    }
    out
}
