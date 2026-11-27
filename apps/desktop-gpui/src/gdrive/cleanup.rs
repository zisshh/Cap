#[cfg(test)]
mod tests;

use std::{
    collections::{HashMap, HashSet},
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{
        Arc, LazyLock, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
};

use cap_gdrive::verify::{UploadProof, VerifyError, VerifyOptions, VerifyRequest, verify_upload};
use cap_recording::upload_resume::UploadLock;

use super::{DriveError, DriveShare, LinkVisibility};
use crate::i18n::tr;
use crate::library::{
    HeldBy, ProjectBeingDeleted, TrashError, TrashFn, trash_recording_directory_in,
};
use crate::store::{GENERAL_SETTINGS, set_store_setting, store_section};
use crate::upload::queue::{self, UploadPhase};

pub(crate) const TRASH_AFTER_SAVE_KEY: &str = "driveTrashAfterSave";
const FAKE_TRASH_DIR_ENV: &str = "CAP_GPUI_FAKE_TRASH_DIR";

pub(crate) fn trash_after_save() -> bool {
    cfg!(target_os = "macos")
        && store_section(GENERAL_SETTINGS)
            .get(TRASH_AFTER_SAVE_KEY)
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false)
}

pub(crate) fn cleanup_enabled() -> bool {
    trash_after_save() && super::share_provider() == super::ShareProvider::GoogleDrive
}

pub(crate) fn set_trash_after_save(on: bool) -> bool {
    cfg!(target_os = "macos")
        && set_store_setting(
            GENERAL_SETTINGS,
            TRASH_AFTER_SAVE_KEY,
            serde_json::Value::Bool(on),
        )
}

pub(crate) fn trash_row_visible(offers_provider: bool) -> bool {
    cfg!(target_os = "macos") && offers_provider
}

pub(crate) fn live_trash() -> TrashFn {
    Arc::new(|path: &Path| {
        if !cfg!(target_os = "macos") {
            return Err("moving to the Trash is only supported on macOS".to_string());
        }
        if cfg!(debug_assertions)
            && let Some(dir) = std::env::var_os(FAKE_TRASH_DIR_ENV).filter(|dir| !dir.is_empty())
        {
            return move_into(Path::new(&dir), path);
        }
        crate::unused_media::move_to_trash(path)
    })
}

fn move_into(dir: &Path, path: &Path) -> Result<(), String> {
    let name = path
        .file_name()
        .ok_or_else(|| "the recording folder has no name".to_string())?;
    std::fs::rename(path, dir.join(name)).map_err(|error| error.to_string())
}

pub(crate) type RulesWait =
    Arc<dyn Fn(PathBuf) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>;
pub(crate) type RulesActive = Arc<dyn Fn(&Path) -> bool + Send + Sync>;
pub(crate) type Enabled = Arc<dyn Fn() -> bool + Send + Sync>;

#[derive(Clone)]
pub(crate) struct CleanupEnv {
    pub drive_dir: PathBuf,
    pub endpoints: cap_gdrive::Endpoints,
    pub recordings_dirs: Vec<PathBuf>,
    pub verify: VerifyOptions,
    pub enabled: Enabled,
    pub trash: TrashFn,
    pub rules_wait: RulesWait,
    pub rules_active: RulesActive,
}

impl CleanupEnv {
    pub(crate) fn live() -> Self {
        Self {
            drive_dir: super::account::default_dir(),
            endpoints: super::account::endpoints(),
            recordings_dirs: crate::library::known_recordings_dirs(),
            verify: VerifyOptions::default(),
            enabled: Arc::new(cleanup_enabled),
            trash: live_trash(),
            rules_wait: Arc::new(|dir: PathBuf| {
                Box::pin(async move { crate::automation::rules_finished_for(&dir).await })
            }),
            rules_active: Arc::new(crate::automation::runs_active_for),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Kept {
    Private,
    NotVerified(VerifyError),
    EditedAfterSave,
    CopySavedInside,
    OpenInEditor,
    InUse,
    NotComplete,
    Recovered,
    CapUploadPending,
    NotInRecordings,
    TrashFailed(String),
    Cancelled,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Cleanup {
    Off,
    Gone,
    Trashed,
    Kept(Kept),
}

impl From<Kept> for Cleanup {
    fn from(kept: Kept) -> Self {
        Self::Kept(kept)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct EditFingerprint {
    pub config_md5: Option<String>,
    pub captions_md5: Option<String>,
}

fn content_md5(path: &Path) -> Result<Option<String>, String> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(cap_gdrive::verify::md5_hex(&bytes))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("{}: {error}", path.display())),
    }
}

pub(crate) fn edit_fingerprint(project_dir: &Path) -> Result<EditFingerprint, String> {
    Ok(EditFingerprint {
        config_md5: content_md5(&project_dir.join("project-config.json"))?,
        captions_md5: content_md5(&project_dir.join("captions.json"))?,
    })
}

pub(crate) struct SavedShare {
    pub project_dir: PathBuf,
    pub file: PathBuf,
    pub share: DriveShare,
    pub editor: Option<EditorChecks>,
    pub cancel: Arc<AtomicBool>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct EditorChecks {
    pub fingerprint: EditFingerprint,
    pub copy_saved_inside: bool,
}

pub(crate) async fn trash_saved(saved: SavedShare, env: &CleanupEnv) -> Cleanup {
    let mut report = Report::new(&saved.project_dir);
    if !(env.enabled)() {
        return report.finish(Cleanup::Off);
    }
    if is_gone(&saved.project_dir) {
        return report.finish(Cleanup::Gone);
    }
    let Some(_running) = Running::claim(&saved.project_dir) else {
        report.outcome = Some("kept: another cleanup of this recording is already running".into());
        return Cleanup::Kept(Kept::Cancelled);
    };
    let result = match prove_and_move(&saved, env).await {
        Ok(()) => Cleanup::Trashed,
        Err(Cleanup::Kept(_)) if is_gone(&saved.project_dir) => Cleanup::Gone,
        Err(result) => result,
    };
    report.finish(result)
}

struct Report {
    recording: String,
    outcome: Option<String>,
}

impl Report {
    fn new(project_dir: &Path) -> Self {
        Self {
            recording: folder_name(project_dir),
            outcome: None,
        }
    }

    fn finish(&mut self, result: Cleanup) -> Cleanup {
        self.outcome = Some(describe(&result));
        result
    }
}

impl Drop for Report {
    fn drop(&mut self) {
        let recording = &self.recording;
        match &self.outcome {
            Some(outcome) => tracing::info!("Drive cleanup of {recording}: {outcome}"),
            None if std::thread::panicking() => {
                tracing::warn!("Drive cleanup of {recording}: stopped by a panic")
            }
            None => tracing::info!(
                "Drive cleanup of {recording}: stopped before it finished; a move already asked for still completes"
            ),
        }
    }
}

fn folder_name(project_dir: &Path) -> String {
    project_dir.file_name().map_or_else(
        || project_dir.display().to_string(),
        |name| name.to_string_lossy().into_owned(),
    )
}

fn describe(result: &Cleanup) -> String {
    let kept = match result {
        Cleanup::Off => return "not run: the setting is off or Google Drive is not chosen".into(),
        Cleanup::Gone => return "nothing to move: the folder is gone".into(),
        Cleanup::Trashed => return "moved to the Trash".into(),
        Cleanup::Kept(kept) => kept,
    };
    let reason = match kept {
        Kept::Private => "the link is not public".to_string(),
        Kept::NotVerified(error) => {
            ["the Drive copy was not verified: ", &error.to_string()].concat()
        }
        Kept::EditedAfterSave => "it was edited after it was saved".into(),
        Kept::CopySavedInside => "a copy was saved inside the recording".into(),
        Kept::OpenInEditor => "it is open in an editor".into(),
        Kept::InUse => "it is being recorded, shared, uploaded, recovered or deleted".into(),
        Kept::NotComplete => "the recording is not complete".into(),
        Kept::Recovered => "the recording was recovered".into(),
        Kept::CapUploadPending => "a Cap upload is pending or keeps it".into(),
        Kept::NotInRecordings => {
            "it is not in the recordings folder or not the folder that was checked".into()
        }
        Kept::TrashFailed(message) => ["the Trash refused it: ", message].concat(),
        Kept::Cancelled => "cancelled".into(),
    };
    ["kept: ", &reason].concat()
}

static RUNNING: LazyLock<Mutex<HashSet<PathBuf>>> = LazyLock::new(Mutex::default);

fn running() -> MutexGuard<'static, HashSet<PathBuf>> {
    RUNNING.lock().unwrap_or_else(PoisonError::into_inner)
}

struct Running(PathBuf);

impl Running {
    fn claim(project_dir: &Path) -> Option<Self> {
        let key = session_key(project_dir);
        let claimed = running().insert(key.clone());
        claimed.then(|| Self(key))
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        running().remove(&self.0);
    }
}

struct RecoveryHold {
    _file: std::fs::File,
    #[cfg(unix)]
    identity: (u64, u64),
}

impl RecoveryHold {
    #[cfg(unix)]
    fn acquire(project_dir: &Path) -> Option<Self> {
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

        if project_dir
            .symlink_metadata()
            .ok()?
            .file_type()
            .is_symlink()
        {
            return None;
        }
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(project_dir.join(RECOVERY_LOCK))
            .ok()?;
        let metadata = file.metadata().ok()?;
        if !metadata.is_file()
            || metadata.len() != 0
            || metadata.nlink() != 1
            || metadata.uid() != unsafe { libc::geteuid() }
        {
            return None;
        }
        let identity = (metadata.dev(), metadata.ino());
        (unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0).then_some(
            Self {
                _file: file,
                identity,
            },
        )
    }

    #[cfg(not(unix))]
    fn acquire(_project_dir: &Path) -> Option<Self> {
        None
    }

    #[cfg(unix)]
    fn is_in(&self, project_dir: &Path) -> bool {
        use std::os::unix::fs::MetadataExt;

        project_dir
            .join(RECOVERY_LOCK)
            .symlink_metadata()
            .is_ok_and(|metadata| {
                metadata.is_file() && (metadata.dev(), metadata.ino()) == self.identity
            })
    }

    #[cfg(not(unix))]
    fn is_in(&self, _project_dir: &Path) -> bool {
        false
    }
}

#[cfg(any(unix, test))]
const RECOVERY_LOCK: &str = ".recovery.lock";
const RECOVERY_PUBLICATION: &str = ".recovery-publication.json";

struct Held {
    _slot: super::ShareSlot,
    _upload: UploadLock,
    recovery: RecoveryHold,
    deleting: ProjectBeingDeleted,
}

async fn prove_and_move(saved: &SavedShare, env: &CleanupEnv) -> Result<(), Cleanup> {
    let project_dir = &saved.project_dir;
    if saved.share.visibility != LinkVisibility::Public {
        return Err(Kept::Private.into());
    }
    (env.rules_wait)(project_dir.clone()).await;
    still_wanted(saved, env)?;

    let slot = super::ShareSlot::claim(project_dir).ok_or(Kept::InUse)?;
    let upload = UploadLock::acquire(project_dir).map_err(|_| Kept::InUse)?;
    in_recordings(project_dir, env)?;
    crate::library::ensure_not_recording_in_progress(project_dir).map_err(|_| Kept::InUse)?;
    let recovery = RecoveryHold::acquire(project_dir).ok_or(Kept::InUse)?;
    let deleting =
        ProjectBeingDeleted::begin_exclusive(project_dir).map_err(|held| match held {
            HeldBy::Editor => Kept::OpenInEditor,
            HeldBy::Deleter => Kept::InUse,
        })?;
    if (env.rules_active)(project_dir) {
        return Err(Kept::InUse.into());
    }

    check_gates(saved, env)?;
    prove(project_dir, &saved.file, &saved.share, env, &saved.cancel).await?;
    still_wanted(saved, env)?;
    let held = Held {
        _slot: slot,
        _upload: upload,
        recovery,
        deleting,
    };
    move_saved_to_trash(held, saved, env).await
}

fn is_gone(project_dir: &Path) -> bool {
    matches!(project_dir.try_exists(), Ok(false))
}

fn stop_reason(cancel: &AtomicBool, enabled: &Enabled) -> Option<Cleanup> {
    let off = !enabled();
    if cancel.load(Ordering::SeqCst) {
        return Some(Kept::Cancelled.into());
    }
    off.then_some(Cleanup::Off)
}

fn still_wanted(saved: &SavedShare, env: &CleanupEnv) -> Result<(), Cleanup> {
    if let Some(stop) = stop_reason(&saved.cancel, &env.enabled) {
        return Err(stop);
    }
    if is_gone(&saved.project_dir) {
        return Err(Cleanup::Gone);
    }
    Ok(())
}

fn not_cancelled(cancel: &AtomicBool) -> Result<(), Kept> {
    if cancel.load(Ordering::SeqCst) {
        return Err(Kept::Cancelled);
    }
    Ok(())
}

fn in_recordings(project_dir: &Path, env: &CleanupEnv) -> Result<(), Kept> {
    match crate::library::recording_target_in(&env.recordings_dirs, project_dir) {
        Ok(Some(_)) => Ok(()),
        _ => Err(Kept::NotInRecordings),
    }
}

fn check_gates(saved: &SavedShare, env: &CleanupEnv) -> Result<(), Kept> {
    let project_dir = &saved.project_dir;
    in_recordings(project_dir, env)?;
    let meta =
        cap_project::RecordingMeta::load_for_project(project_dir).map_err(|_| Kept::NotComplete)?;
    if !crate::library::recording_is_complete(&meta) {
        return Err(Kept::NotComplete);
    }
    if was_recovered(project_dir) {
        return Err(Kept::Recovered);
    }
    match queue::read_state(project_dir) {
        Ok(None) => {}
        Ok(Some(state)) if state.phase != UploadPhase::Verified => {
            return Err(Kept::CapUploadPending);
        }
        Ok(Some(state)) if queue::preserves_local(&state) => return Err(Kept::Recovered),
        Ok(Some(_)) => {}
        Err(_) => return Err(Kept::CapUploadPending),
    }
    if let Some(editor) = &saved.editor {
        if editor.copy_saved_inside {
            return Err(Kept::CopySavedInside);
        }
        if edit_fingerprint(project_dir).as_ref() != Ok(&editor.fingerprint) {
            return Err(Kept::EditedAfterSave);
        }
    }
    Ok(())
}

fn was_recovered(project_dir: &Path) -> bool {
    !matches!(
        project_dir.join(RECOVERY_PUBLICATION).symlink_metadata(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound
    ) || ["display", "audio"]
        .iter()
        .any(|track| holds_unsealed(&project_dir.join("content").join(track)))
}

fn holds_unsealed(track_dir: &Path) -> bool {
    match std::fs::read_dir(track_dir) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(_) => true,
        Ok(entries) => entries.into_iter().any(|entry| {
            entry.map_or(true, |entry| {
                entry.file_name().to_string_lossy().ends_with(".unsealed")
            })
        }),
    }
}

async fn prove(
    project_dir: &Path,
    file: &Path,
    share: &DriveShare,
    env: &CleanupEnv,
    cancel: &AtomicBool,
) -> Result<UploadProof, Kept> {
    let not_verified = |error: DriveError| Kept::NotVerified(VerifyError::Drive(error));
    if super::account::load(&env.drive_dir).account.is_none() {
        return Err(not_verified(DriveError::NotConnected));
    }
    let tokens = super::account::AccountTokens::new(env.drive_dir.clone(), env.endpoints.clone())
        .map_err(not_verified)?;
    let http = cap_gdrive::api::DriveHttp::new().map_err(not_verified)?;
    let request = VerifyRequest {
        sidecar_dir: project_dir,
        file,
        share,
        options: env.verify.clone(),
    };
    verify_upload(&http, &env.endpoints, &tokens, request, cancel)
        .await
        .map_err(|error| match error {
            VerifyError::Cancelled => Kept::Cancelled,
            other => Kept::NotVerified(other),
        })
}

pub(crate) async fn check_saved(
    project_dir: &Path,
    file: &Path,
    share: &DriveShare,
    env: &CleanupEnv,
) -> Result<UploadProof, Kept> {
    if share.visibility != LinkVisibility::Public {
        return Err(Kept::Private);
    }
    prove(project_dir, file, share, env, &AtomicBool::new(false)).await
}

async fn move_saved_to_trash(
    held: Held,
    saved: &SavedShare,
    env: &CleanupEnv,
) -> Result<(), Cleanup> {
    crate::transcription::cancel_refinement(&saved.project_dir);
    not_cancelled(&saved.cancel)?;
    tracing::info!(
        "Drive cleanup of {}: the Drive copy {} is checked; asking to move the recording to the Trash",
        folder_name(&saved.project_dir),
        saved.share.file_id
    );
    let (sender, receiver) = tokio::sync::oneshot::channel();
    let dirs = env.recordings_dirs.clone();
    let trash = env.trash.clone();
    let enabled = env.enabled.clone();
    let cancel = saved.cancel.clone();
    let path = saved.project_dir.clone();
    std::thread::Builder::new()
        .name("cap-drive-trash".into())
        .spawn(move || {
            let mut stopped = None;
            let result = trash_recording_directory_in(
                &dirs,
                &path,
                &held.deleting,
                |canonical| held.recovery.is_in(canonical),
                || {
                    stopped = stop_reason(&cancel, &enabled);
                    stopped.is_none()
                },
                &trash,
            );
            drop(held);
            let _ = sender.send((result, stopped));
        })
        .map_err(|error| Kept::TrashFailed(error.to_string()))?;
    let (result, stopped) = receiver
        .await
        .map_err(|_| Kept::TrashFailed("the Trash thread stopped".into()))?;
    result.map_err(|error| match error {
        TrashError::Refused(_) => Kept::NotInRecordings.into(),
        TrashError::Gone => Cleanup::Gone,
        TrashError::ThumbnailBusy => Kept::InUse.into(),
        TrashError::Stopped => stopped.unwrap_or(Cleanup::Kept(Kept::Cancelled)),
        TrashError::Trash(message) => Kept::TrashFailed(message).into(),
    })
}

struct Armed {
    share: DriveShare,
    file: PathBuf,
    fingerprint: EditFingerprint,
    copy_saved_inside: bool,
}

static ARMED: LazyLock<Mutex<HashMap<PathBuf, Armed>>> = LazyLock::new(Mutex::default);
static COPIED_INSIDE: LazyLock<Mutex<HashSet<PathBuf>>> = LazyLock::new(Mutex::default);

fn armed() -> MutexGuard<'static, HashMap<PathBuf, Armed>> {
    ARMED.lock().unwrap_or_else(PoisonError::into_inner)
}

fn copied_inside() -> MutexGuard<'static, HashSet<PathBuf>> {
    COPIED_INSIDE.lock().unwrap_or_else(PoisonError::into_inner)
}

fn session_key(project_dir: &Path) -> PathBuf {
    project_dir
        .canonicalize()
        .unwrap_or_else(|_| project_dir.to_path_buf())
}

pub(crate) fn arm(
    project_dir: &Path,
    share: DriveShare,
    file: PathBuf,
    fingerprint: EditFingerprint,
) -> Result<(), Kept> {
    let key = session_key(project_dir);
    if copied_inside().contains(&key) {
        return Err(Kept::CopySavedInside);
    }
    if edit_fingerprint(project_dir).as_ref() != Ok(&fingerprint) {
        return Err(Kept::EditedAfterSave);
    }
    armed().insert(
        key,
        Armed {
            share,
            file,
            fingerprint,
            copy_saved_inside: false,
        },
    );
    Ok(())
}

pub(crate) fn disarm(project_dir: &Path) {
    armed().remove(&session_key(project_dir));
}

pub(crate) fn forget_session(project_dir: &Path) {
    let key = session_key(project_dir);
    armed().remove(&key);
    copied_inside().remove(&key);
}

fn saved_inside(project_dir: &Path, saved_to: &Path) -> bool {
    let folder = session_key(project_dir);
    let target = saved_to
        .canonicalize()
        .ok()
        .or_else(|| {
            let parent = saved_to.parent()?.canonicalize().ok()?;
            Some(parent.join(saved_to.file_name()?))
        })
        .unwrap_or_else(|| saved_to.to_path_buf());
    target.starts_with(&folder) || saved_to.starts_with(project_dir)
}

pub(crate) fn note_local_save(project_dir: &Path, saved_to: &Path) {
    if !saved_inside(project_dir, saved_to) {
        return;
    }
    let key = session_key(project_dir);
    if let Some(entry) = armed().get_mut(&key) {
        entry.copy_saved_inside = true;
    }
    copied_inside().insert(key);
}

pub(crate) fn is_armed(project_dir: &Path) -> bool {
    armed().contains_key(&session_key(project_dir))
}

pub(crate) async fn trash_armed_after_close(
    project_dir: PathBuf,
    env: CleanupEnv,
) -> Option<Cleanup> {
    let key = session_key(&project_dir);
    let entry = armed().remove(&key)?;
    let copy_saved_inside = entry.copy_saved_inside || copied_inside().contains(&key);
    let saved = SavedShare {
        project_dir,
        file: entry.file,
        share: entry.share,
        editor: Some(EditorChecks {
            fingerprint: entry.fingerprint,
            copy_saved_inside,
        }),
        cancel: Arc::new(AtomicBool::new(false)),
    };
    Some(trash_saved(saved, &env).await)
}

pub(crate) fn kept_message(kept: &Kept) -> Option<String> {
    let message = match kept {
        Kept::Cancelled
        | Kept::NotVerified(VerifyError::Cancelled | VerifyError::Drive(DriveError::Cancelled)) => {
            return None;
        }
        Kept::Private | Kept::NotVerified(VerifyError::NotPublic) => {
            tr::gdrive::kept_private().into()
        }
        Kept::NotVerified(VerifyError::ChecksumMissing) => {
            tr::gdrive::kept_checksum_missing().into()
        }
        Kept::NotVerified(VerifyError::SizeMismatch { .. } | VerifyError::ChecksumMismatch) => {
            tr::gdrive::kept_mismatch().into()
        }
        Kept::NotVerified(VerifyError::RemoteMissing | VerifyError::RemoteTrashed) => {
            tr::gdrive::kept_remote_missing().into()
        }
        Kept::NotVerified(VerifyError::LocalChanged | VerifyError::LocalUnreadable(_)) => {
            tr::gdrive::kept_changed().into()
        }
        Kept::NotVerified(VerifyError::SidecarMissing | VerifyError::SidecarMismatch(_)) => {
            tr::gdrive::kept_record().into()
        }
        Kept::NotVerified(VerifyError::Drive(DriveError::Offline)) => {
            tr::gdrive::kept_offline().into()
        }
        Kept::NotVerified(VerifyError::Drive(error)) => tr::gdrive::kept_drive_error(error),
        Kept::EditedAfterSave => tr::gdrive::kept_edited().into(),
        Kept::CopySavedInside => tr::gdrive::kept_copy_inside().into(),
        Kept::OpenInEditor => tr::gdrive::kept_open_in_editor().into(),
        Kept::InUse => tr::gdrive::kept_in_use().into(),
        Kept::NotComplete => tr::gdrive::kept_not_complete().into(),
        Kept::Recovered => tr::gdrive::kept_recovered().into(),
        Kept::CapUploadPending => tr::gdrive::kept_cap_upload().into(),
        Kept::NotInRecordings => tr::gdrive::kept_not_in_library().into(),
        Kept::TrashFailed(_) => tr::gdrive::kept_trash_failed().into(),
    };
    Some(message)
}

pub(crate) fn trashed_message(title: &str) -> String {
    tr::gdrive::trashed_body(title)
}

pub(crate) fn notice(result: &Cleanup, title: &str) -> Option<(String, String)> {
    match result {
        Cleanup::Off | Cleanup::Gone => None,
        Cleanup::Trashed => Some((tr::gdrive::trashed_title().into(), trashed_message(title))),
        Cleanup::Kept(kept) => {
            kept_message(kept).map(|body| (tr::gdrive::kept_title().into(), body))
        }
    }
}
