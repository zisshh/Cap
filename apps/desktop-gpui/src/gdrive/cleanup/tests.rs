use std::{sync::atomic::Ordering, time::Duration};

use cap_gdrive::fake::{FakeGoogle, Fault, Misreport};
use cap_recording::recovery::RecoveryManager;
use tokio::sync::oneshot;

use super::*;
use crate::gdrive::{LinkVisibility, ShareRequest, ShareSlot, account};
use crate::library::untouched::{Snapshot, assert_folder_intact, assert_untouched, snapshot};

struct TestStore(tempfile::TempDir);

impl TestStore {
    fn with(contents: &str) -> Self {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("store");
        std::fs::write(&path, contents).unwrap();
        crate::store::set_test_tauri_store_path(Some(path));
        Self(root)
    }

    fn contents(&self) -> String {
        std::fs::read_to_string(self.0.path().join("store")).unwrap()
    }
}

impl Drop for TestStore {
    fn drop(&mut self) {
        crate::store::set_test_tauri_store_path(None);
    }
}

const INSTANT_META: &str = r#"{"pretty_name":"Demo","sharing":null,"fps":30,"sample_rate":48000}"#;
const STUDIO_SEGMENTS: &str =
    r#""segments":[{"display":{"path":"content/segments/segment-0/display.mp4","fps":30}}]"#;

#[derive(Clone, Copy)]
enum Kind {
    Instant,
    Studio,
}

impl Kind {
    fn output(self) -> &'static str {
        match self {
            Self::Instant => "content/output.mp4",
            Self::Studio => "output/result.mp4",
        }
    }

    fn meta(self) -> String {
        match self {
            Self::Instant => INSTANT_META.to_string(),
            Self::Studio => studio_meta(None),
        }
    }
}

fn studio_meta(status: Option<&str>) -> String {
    let status = status
        .map(|status| [",\"status\":", status].concat())
        .unwrap_or_default();
    [
        "{\"pretty_name\":\"Demo\",\"sharing\":null,",
        STUDIO_SEGMENTS,
        &status,
        "}",
    ]
    .concat()
}

fn media() -> Vec<u8> {
    (0..64 * 1024).map(|index| (index % 251) as u8).collect()
}

fn upload_state(phase: &str, preserve_local: bool) -> String {
    serde_json::json!({
        "version": 1,
        "video_id": "video-1",
        "server_url": "https://cap.example",
        "owner_id": null,
        "kind": "Mp4",
        "requested_audio": null,
        "preserve_local": preserve_local,
        "phase": phase,
        "attempt_count": 0,
        "last_error": null,
        "next_retry_at": null,
        "verification": null,
        "receipt": null,
    })
    .to_string()
}

fn closed_port_endpoints() -> cap_gdrive::Endpoints {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    drop(listener);
    cap_gdrive::Endpoints::local(&["http://", &address.to_string()].concat())
}

struct Fixture {
    root: tempfile::TempDir,
    fake: FakeGoogle,
    drive_dir: PathBuf,
    recordings: PathBuf,
    trash_dir: PathBuf,
    project: PathBuf,
    file: PathBuf,
    share: DriveShare,
    enabled: Arc<AtomicBool>,
    drive: Arc<AtomicBool>,
    active: Arc<AtomicBool>,
    calls: Arc<Mutex<Vec<PathBuf>>>,
    trash_error: Arc<Mutex<Option<String>>>,
    _watchdog: Watchdog,
}

const TEST_LIMIT: Duration = Duration::from_secs(30);

struct Watchdog {
    _finished: std::sync::mpsc::Sender<()>,
}

impl Watchdog {
    fn start() -> Self {
        let name = std::thread::current()
            .name()
            .unwrap_or("a cleanup test")
            .to_string();
        let (finished, wait) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            if let Err(std::sync::mpsc::RecvTimeoutError::Timeout) = wait.recv_timeout(TEST_LIMIT) {
                use std::io::Write;
                let _ = writeln!(
                    std::io::stderr(),
                    "{name} did not finish within {TEST_LIMIT:?}, so something waits forever"
                );
                std::process::abort();
            }
        });
        Self {
            _finished: finished,
        }
    }
}

impl Fixture {
    async fn new(kind: Kind) -> Self {
        let watchdog = Watchdog::start();
        let fake = FakeGoogle::start();
        let root = tempfile::tempdir().unwrap();
        let drive_dir = root.path().join("app-data").join(account::DIR);
        account::save_client(&drive_dir, "drive-id", Some("drive-secret")).unwrap();
        fake.issue_code("code", "refresh-1", cap_gdrive::DRIVE_FILE_SCOPE);
        account::save_account(
            &drive_dir,
            &account::StoredAccount {
                email: Some("me@example.com".into()),
                refresh_token: "refresh-1".into(),
                scope: cap_gdrive::DRIVE_FILE_SCOPE.into(),
                connected_at_ms: 1,
            },
        )
        .unwrap();
        let recordings = root.path().join("recordings");
        let trash_dir = root.path().join("trash");
        std::fs::create_dir_all(&trash_dir).unwrap();
        let project = recordings.join("Demo.cap");
        let file = project.join(kind.output());
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(project.join("recording-meta.json"), kind.meta()).unwrap();
        std::fs::write(&file, media()).unwrap();
        std::fs::write(project.join("project-config.json"), b"{\"cursor\":1}").unwrap();
        std::fs::write(project.join("captions.json"), b"{\"segments\":[]}").unwrap();
        RecoveryManager::restore_interrupted_recovery(&project).unwrap();
        assert!(project.join(RECOVERY_LOCK).is_file());
        let mut fixture = Self {
            root,
            fake,
            drive_dir,
            recordings,
            trash_dir,
            project,
            file,
            share: DriveShare {
                file_id: String::new(),
                web_view_link: String::new(),
                folder_id: String::new(),
                visibility: LinkVisibility::Public,
                reused: false,
            },
            enabled: Arc::new(AtomicBool::new(true)),
            drive: Arc::new(AtomicBool::new(true)),
            active: Arc::new(AtomicBool::new(false)),
            calls: Arc::default(),
            trash_error: Arc::default(),
            _watchdog: watchdog,
        };
        fixture.share = fixture.share_again().await;
        fixture
    }

    async fn share_again(&self) -> DriveShare {
        crate::gdrive::share_recording_in(
            &self.drive_dir,
            &self.fake.endpoints(),
            ShareRequest {
                project_dir: self.project.clone(),
                file: self.file.clone(),
                title: "Demo".into(),
                progress: Arc::new(|_| {}),
                cancel: Arc::new(AtomicBool::new(false)),
            },
        )
        .await
        .expect("the fake accepts the upload")
    }

    fn env(&self) -> CleanupEnv {
        let enabled = self.enabled.clone();
        let drive = self.drive.clone();
        let active = self.active.clone();
        let calls = self.calls.clone();
        let trash_error = self.trash_error.clone();
        let trash_dir = self.trash_dir.clone();
        CleanupEnv {
            drive_dir: self.drive_dir.clone(),
            endpoints: self.fake.endpoints(),
            recordings_dirs: vec![self.recordings.clone()],
            verify: VerifyOptions {
                checksum_attempts: 3,
                checksum_wait: Duration::ZERO,
            },
            enabled: Arc::new(move || {
                enabled.load(Ordering::SeqCst) && drive.load(Ordering::SeqCst)
            }),
            trash: Arc::new(move |path: &Path| {
                calls.lock().unwrap().push(path.to_path_buf());
                if let Some(message) = trash_error.lock().unwrap().clone() {
                    return Err(message);
                }
                move_into(&trash_dir, path)
            }),
            rules_wait: Arc::new(|_| Box::pin(async {})),
            rules_active: Arc::new(move |_: &Path| active.load(Ordering::SeqCst)),
        }
    }

    fn saved(&self) -> SavedShare {
        self.saved_at(&self.project)
    }

    fn saved_at(&self, project_dir: &Path) -> SavedShare {
        SavedShare {
            project_dir: project_dir.to_path_buf(),
            file: self.file.clone(),
            share: self.share.clone(),
            editor: None,
            cancel: Arc::new(AtomicBool::new(false)),
        }
    }

    fn calls(&self) -> Vec<PathBuf> {
        self.calls.lock().unwrap().clone()
    }

    fn canonical(&self) -> PathBuf {
        self.project.canonicalize().unwrap()
    }

    fn in_trash(&self) -> PathBuf {
        self.trash_dir.join("Demo.cap")
    }

    fn listed(&self) -> Vec<PathBuf> {
        crate::library::list_recordings_in(std::slice::from_ref(&self.recordings))
            .into_iter()
            .map(|item| item.path)
            .collect()
    }

    fn set_sidecar(&self, edit: impl FnOnce(&mut cap_gdrive::sidecar::Sidecar)) {
        let mut sidecar = cap_gdrive::sidecar::load(&self.project).unwrap();
        edit(&mut sidecar);
        cap_gdrive::sidecar::save(&self.project, &sidecar).unwrap();
    }

    async fn expect_kept(&self, saved: SavedShare, env: &CleanupEnv, kept: Kept) {
        let before = snapshot(&self.project);
        assert_eq!(trash_saved(saved, env).await, Cleanup::Kept(kept));
        assert_untouched(&self.project, &before, &self.calls());
    }

    async fn expect_trashed(&self) {
        let canonical = self.canonical();
        assert_eq!(
            trash_saved(self.saved(), &self.env()).await,
            Cleanup::Trashed
        );
        assert_eq!(self.calls(), [canonical]);
        assert!(!self.project.exists());
        assert!(self.in_trash().is_dir());
        assert!(!self.listed().contains(&self.project));
    }

    fn hold(&self) -> Held {
        Held {
            _slot: ShareSlot::claim(&self.project).unwrap(),
            _upload: UploadLock::acquire(&self.project).unwrap(),
            recovery: RecoveryHold::acquire(&self.project).unwrap(),
            deleting: ProjectBeingDeleted::begin_exclusive(&self.project).unwrap(),
        }
    }

    fn assert_held(&self) {
        assert!(ShareSlot::claim(&self.project).is_none());
        assert!(UploadLock::acquire(&self.project).is_err());
        assert!(RecoveryManager::restore_interrupted_recovery(&self.project).is_err());
        assert!(ProjectBeingDeleted::begin(&self.project).is_err());
        assert!(crate::library::ProjectOpenInEditor::begin(&self.project).is_none());
    }

    fn assert_released(&self) {
        assert!(ShareSlot::claim(&self.project).is_some());
        assert!(UploadLock::acquire(&self.project).is_ok());
        assert!(RecoveryManager::restore_interrupted_recovery(&self.project).is_ok());
        assert!(ProjectBeingDeleted::begin_exclusive(&self.project).is_ok());
    }

    fn arm_now(&self) {
        let fingerprint = edit_fingerprint(&self.project).unwrap();
        arm(
            &self.project,
            self.share.clone(),
            self.file.clone(),
            fingerprint,
        )
        .unwrap();
    }
}

fn gated_rules() -> (RulesWait, oneshot::Receiver<()>, oneshot::Sender<()>) {
    let (reached_tx, reached_rx) = oneshot::channel();
    let (gate_tx, gate_rx) = oneshot::channel::<()>();
    let pair = Arc::new(Mutex::new(Some((reached_tx, gate_rx))));
    let wait: RulesWait = Arc::new(move |_| {
        let pair = pair.lock().unwrap().take();
        Box::pin(async move {
            if let Some((reached, gate)) = pair {
                let _ = reached.send(());
                let _ = gate.await;
            }
        })
    });
    (wait, reached_rx, gate_tx)
}

#[test]
fn the_setting_is_off_until_turned_on() {
    let _store = TestStore::with("{}");
    assert!(!trash_after_save());
    let _store = TestStore::with(r#"{"general_settings":{"driveTrashAfterSave":"yes"}}"#);
    assert!(!trash_after_save());
}

#[test]
fn c25_the_feature_exists_only_on_macos() {
    let store = TestStore::with(r#"{"general_settings":{"driveTrashAfterSave":true}}"#);
    if cfg!(target_os = "macos") {
        assert!(trash_after_save());
        assert!(trash_row_visible(true));
        assert!(!trash_row_visible(false));
        assert!(set_trash_after_save(false));
        assert!(!trash_after_save());
        return;
    }
    let before_store = store.contents();
    assert!(!trash_after_save());
    assert!(!set_trash_after_save(true));
    assert!(!set_trash_after_save(false));
    assert_eq!(store.contents(), before_store);
    assert!(!trash_row_visible(true));

    let root = tempfile::tempdir().unwrap();
    let project = root.path().join("Demo.cap");
    std::fs::create_dir_all(project.join("content")).unwrap();
    std::fs::write(project.join("content/output.mp4"), b"video").unwrap();
    let before = snapshot(&project);
    assert!(live_trash()(&project).is_err());
    assert_untouched(&project, &before, &[]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn c1_with_the_setting_off_nothing_is_read_or_moved() {
    let fixture = Fixture::new(Kind::Instant).await;
    fixture.enabled.store(false, Ordering::SeqCst);
    let requests = fixture.fake.requests().len();
    let before = snapshot(&fixture.project);
    assert_eq!(
        trash_saved(fixture.saved(), &fixture.env()).await,
        Cleanup::Off
    );
    assert_eq!(fixture.fake.requests().len(), requests);
    assert_untouched(&fixture.project, &before, &fixture.calls());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn c2_a_private_link_keeps_the_recording() {
    let fixture = Fixture::new(Kind::Instant).await;
    let mut saved = fixture.saved();
    saved.share.visibility = LinkVisibility::Private(crate::gdrive::PrivateReason::RateLimited);
    fixture
        .expect_kept(saved, &fixture.env(), Kept::Private)
        .await;
    assert_eq!(
        kept_message(&Kept::NotVerified(VerifyError::NotPublic)).as_deref(),
        Some(tr::gdrive::kept_private())
    );
    assert_eq!(
        kept_message(&Kept::Private).as_deref(),
        Some(tr::gdrive::kept_private())
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn c3_each_failed_proof_keeps_the_recording() {
    let fixture = Fixture::new(Kind::Instant).await;
    let local = media().len() as u64;
    let id = fixture.share.file_id.clone();

    fixture.fake.misreport(&id, Misreport::Size(local - 1));
    let kept = Kept::NotVerified(VerifyError::SizeMismatch {
        local,
        remote: Some(local - 1),
    });
    fixture
        .expect_kept(fixture.saved(), &fixture.env(), kept)
        .await;

    fixture
        .fake
        .misreport(&id, Misreport::Checksum("00000000000000000000000000000000"));
    let kept = Kept::NotVerified(VerifyError::ChecksumMismatch);
    fixture
        .expect_kept(fixture.saved(), &fixture.env(), kept)
        .await;

    fixture.fake.misreport(&id, Misreport::NoChecksum);
    let kept = Kept::NotVerified(VerifyError::ChecksumMissing);
    fixture
        .expect_kept(fixture.saved(), &fixture.env(), kept)
        .await;

    let mut offline = fixture.env();
    offline.endpoints = closed_port_endpoints();
    let kept = Kept::NotVerified(VerifyError::Drive(DriveError::Offline));
    fixture.expect_kept(fixture.saved(), &offline, kept).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn c3_a_drive_file_that_is_gone_keeps_the_recording() {
    let fixture = Fixture::new(Kind::Instant).await;
    let id = fixture.share.file_id.clone();
    fixture.fake.trash(&id);
    let kept = Kept::NotVerified(VerifyError::RemoteTrashed);
    fixture
        .expect_kept(fixture.saved(), &fixture.env(), kept)
        .await;

    fixture.fake.remove_file(&id);
    let kept = Kept::NotVerified(VerifyError::RemoteMissing);
    fixture
        .expect_kept(fixture.saved(), &fixture.env(), kept)
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn c3_a_changed_record_or_file_keeps_the_recording() {
    let fixture = Fixture::new(Kind::Instant).await;
    fixture.set_sidecar(|sidecar| sidecar.file_id = Some("someone-else".into()));
    let kept = Kept::NotVerified(VerifyError::SidecarMismatch("file_id"));
    fixture
        .expect_kept(fixture.saved(), &fixture.env(), kept)
        .await;

    let fixture = Fixture::new(Kind::Instant).await;
    std::fs::write(&fixture.file, b"a shorter, different video").unwrap();
    let kept = Kept::NotVerified(VerifyError::LocalChanged);
    fixture
        .expect_kept(fixture.saved(), &fixture.env(), kept)
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn c4_an_open_editor_keeps_the_recording() {
    let fixture = Fixture::new(Kind::Studio).await;
    let _editor = crate::library::ProjectOpenInEditor::begin(&fixture.project).unwrap();
    fixture
        .expect_kept(fixture.saved(), &fixture.env(), Kept::OpenInEditor)
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn c5_a_live_recording_keeps_the_recording() {
    let fixture = Fixture::new(Kind::Instant).await;
    let _recording = crate::library::RecordingInProgress::begin(&fixture.project);
    fixture
        .expect_kept(fixture.saved(), &fixture.env(), Kept::InUse)
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn c6_a_library_delete_in_progress_keeps_the_recording() {
    let fixture = Fixture::new(Kind::Instant).await;
    let _deleting = crate::library::ProjectBeingDeleted::begin(&fixture.project).unwrap();
    fixture
        .expect_kept(fixture.saved(), &fixture.env(), Kept::InUse)
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn c7_a_running_share_keeps_the_recording_and_starts_no_upload() {
    let fixture = Fixture::new(Kind::Instant).await;
    let sessions = fixture.fake.sessions_started();
    let _running = ShareSlot::claim(&fixture.project).unwrap();
    fixture
        .expect_kept(fixture.saved(), &fixture.env(), Kept::InUse)
        .await;
    assert_eq!(fixture.fake.sessions_started(), sessions);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn c8_a_held_upload_lock_keeps_the_recording() {
    let fixture = Fixture::new(Kind::Instant).await;
    let _lock = cap_recording::upload_resume::UploadLock::acquire(&fixture.project).unwrap();
    fixture
        .expect_kept(fixture.saved(), &fixture.env(), Kept::InUse)
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn c9_a_recording_that_is_not_complete_is_kept() {
    let fixture = Fixture::new(Kind::Studio).await;
    let meta = fixture.project.join("recording-meta.json");
    let unfinished = [
        studio_meta(Some(r#"{"status":"InProgress"}"#)),
        studio_meta(Some(r#"{"status":"NeedsRemux"}"#)),
        studio_meta(Some(r#"{"status":"Failed","error":"boom"}"#)),
        r#"{"pretty_name":"Demo","sharing":null,"recording":true}"#.to_string(),
    ];
    for contents in unfinished {
        std::fs::write(&meta, &contents).unwrap();
        assert!(
            cap_project::RecordingMeta::load_for_project(&fixture.project).is_ok(),
            "{contents}"
        );
        fixture
            .expect_kept(fixture.saved(), &fixture.env(), Kept::NotComplete)
            .await;
    }
    std::fs::write(&meta, b"{ not json").unwrap();
    fixture
        .expect_kept(fixture.saved(), &fixture.env(), Kept::NotComplete)
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn c10_a_recovered_recording_is_kept() {
    let fixture = Fixture::new(Kind::Instant).await;
    let display = fixture.project.join("content/display");
    std::fs::create_dir_all(&display).unwrap();
    std::fs::write(display.join("x.unsealed"), b"").unwrap();
    fixture
        .expect_kept(fixture.saved(), &fixture.env(), Kept::Recovered)
        .await;

    let fixture = Fixture::new(Kind::Instant).await;
    let audio = fixture.project.join("content/audio");
    std::fs::create_dir_all(&audio).unwrap();
    std::fs::write(audio.join("segment_002.m4s.unsealed"), b"").unwrap();
    fixture
        .expect_kept(fixture.saved(), &fixture.env(), Kept::Recovered)
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn c11_a_cap_upload_that_is_not_verified_is_kept() {
    let fixture = Fixture::new(Kind::Instant).await;
    let state = fixture.project.join("instant-upload.json");
    for phase in ["Pending", "Uploading", "Failed", "Retrying"] {
        std::fs::write(&state, upload_state(phase, false)).unwrap();
        fixture
            .expect_kept(fixture.saved(), &fixture.env(), Kept::CapUploadPending)
            .await;
    }
    std::fs::write(&state, b"not a state").unwrap();
    fixture
        .expect_kept(fixture.saved(), &fixture.env(), Kept::CapUploadPending)
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn c31_a_verified_cap_upload_that_keeps_local_is_kept() {
    let fixture = Fixture::new(Kind::Instant).await;
    let state = fixture.project.join("instant-upload.json");
    std::fs::write(&state, upload_state("Verified", true)).unwrap();
    fixture
        .expect_kept(fixture.saved(), &fixture.env(), Kept::Recovered)
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_verified_cap_upload_does_not_stop_the_move() {
    let fixture = Fixture::new(Kind::Instant).await;
    let state = fixture.project.join("instant-upload.json");
    std::fs::write(&state, upload_state("Verified", false)).unwrap();
    fixture.expect_trashed().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn c12_a_folder_outside_the_recordings_folder_is_kept() {
    let fixture = Fixture::new(Kind::Instant).await;
    let mut elsewhere = fixture.env();
    elsewhere.recordings_dirs = vec![fixture.root.path().join("other-recordings")];
    fixture
        .expect_kept(fixture.saved(), &elsewhere, Kept::NotInRecordings)
        .await;

    let dotted = fixture.recordings.join("sub").join("..").join("Demo.cap");
    std::fs::create_dir_all(fixture.recordings.join("sub")).unwrap();
    fixture
        .expect_kept(
            fixture.saved_at(&dotted),
            &fixture.env(),
            Kept::NotInRecordings,
        )
        .await;

    let before = snapshot(&fixture.recordings);
    let result = trash_saved(fixture.saved_at(&fixture.recordings), &fixture.env()).await;
    assert_eq!(result, Cleanup::Kept(Kept::NotInRecordings));
    assert!(fixture.calls().is_empty());
    assert_eq!(snapshot(&fixture.recordings), before);
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn c12_a_link_inside_the_recordings_folder_to_a_folder_outside_is_kept() {
    let fixture = Fixture::new(Kind::Instant).await;
    let outside = fixture.root.path().join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    let moved = outside.join("Demo.cap");
    std::fs::rename(&fixture.project, &moved).unwrap();
    std::os::unix::fs::symlink(&moved, &fixture.project).unwrap();
    let before = snapshot(&moved);
    let result = trash_saved(fixture.saved(), &fixture.env()).await;
    assert_eq!(result, Cleanup::Kept(Kept::InUse));
    assert_untouched(&moved, &before, &fixture.calls());
    assert!(
        fixture
            .project
            .symlink_metadata()
            .unwrap()
            .file_type()
            .is_symlink()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn c13_a_failed_trash_call_is_made_once_and_keeps_the_recording() {
    let fixture = Fixture::new(Kind::Instant).await;
    *fixture.trash_error.lock().unwrap() = Some("no trash".into());
    let canonical = fixture.canonical();
    let before = snapshot(&fixture.project);
    let result = trash_saved(fixture.saved(), &fixture.env()).await;
    assert_eq!(result, Cleanup::Kept(Kept::TrashFailed("no trash".into())));
    assert_eq!(fixture.calls(), [canonical]);
    assert_folder_intact(&fixture.project, &before);
    assert_eq!(
        kept_message(&Kept::TrashFailed("no trash".into())).as_deref(),
        Some(tr::gdrive::kept_trash_failed())
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn c14_the_move_waits_for_rules_on_the_folder() {
    let fixture = Fixture::new(Kind::Instant).await;
    let (wait, reached, gate) = gated_rules();
    let mut env = fixture.env();
    env.rules_wait = wait;
    let saved = fixture.saved();
    let task = tokio::spawn(async move { trash_saved(saved, &env).await });
    reached.await.unwrap();
    assert!(fixture.calls().is_empty());
    assert!(fixture.project.is_dir());
    gate.send(()).unwrap();
    assert_eq!(task.await.unwrap(), Cleanup::Trashed);
    assert_eq!(fixture.calls().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn c14_a_file_changed_by_a_rule_keeps_the_recording() {
    let fixture = Fixture::new(Kind::Instant).await;
    let (wait, reached, gate) = gated_rules();
    let mut env = fixture.env();
    env.rules_wait = wait;
    let saved = fixture.saved();
    let task = tokio::spawn(async move { trash_saved(saved, &env).await });
    reached.await.unwrap();
    std::fs::write(&fixture.file, b"rewritten by a rule").unwrap();
    let before = snapshot(&fixture.project);
    gate.send(()).unwrap();
    assert_eq!(
        task.await.unwrap(),
        Cleanup::Kept(Kept::NotVerified(VerifyError::LocalChanged))
    );
    assert_untouched(&fixture.project, &before, &fixture.calls());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn c15_an_edit_after_arming_keeps_the_recording() {
    let fixture = Fixture::new(Kind::Studio).await;
    fixture.arm_now();
    std::fs::write(
        fixture.project.join("project-config.json"),
        b"{\"cursor\":2}",
    )
    .unwrap();
    let before = snapshot(&fixture.project);
    let result = trash_armed_after_close(fixture.project.clone(), fixture.env()).await;
    assert_eq!(result, Some(Cleanup::Kept(Kept::EditedAfterSave)));
    assert_untouched(&fixture.project, &before, &fixture.calls());
    assert!(!is_armed(&fixture.project));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn c16_a_copy_saved_inside_keeps_the_recording() {
    let fixture = Fixture::new(Kind::Studio).await;
    fixture.arm_now();
    let inside = fixture.project.join("output/mine.mp4");
    std::fs::write(&inside, b"a local copy").unwrap();
    note_local_save(&fixture.project, &inside);
    let before = snapshot(&fixture.project);
    let result = trash_armed_after_close(fixture.project.clone(), fixture.env()).await;
    assert_eq!(result, Some(Cleanup::Kept(Kept::CopySavedInside)));
    assert_untouched(&fixture.project, &before, &fixture.calls());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn c16_a_copy_saved_outside_changes_nothing() {
    let fixture = Fixture::new(Kind::Studio).await;
    fixture.arm_now();
    let outside = fixture.root.path().join("Desktop/mine.mp4");
    std::fs::create_dir_all(outside.parent().unwrap()).unwrap();
    std::fs::write(&outside, b"a local copy").unwrap();
    note_local_save(&fixture.project, &outside);
    assert!(is_armed(&fixture.project));
    let result = trash_armed_after_close(fixture.project.clone(), fixture.env()).await;
    assert_eq!(result, Some(Cleanup::Trashed));
    assert_eq!(fixture.calls().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn c16_a_copy_saved_inside_before_save_to_drive_stops_arming() {
    let fixture = Fixture::new(Kind::Studio).await;
    let inside = fixture.project.join("output/mine.mp4");
    note_local_save(&fixture.project, &inside);
    disarm(&fixture.project);
    let fingerprint = edit_fingerprint(&fixture.project).unwrap();
    let armed = arm(
        &fixture.project,
        fixture.share.clone(),
        fixture.file.clone(),
        fingerprint.clone(),
    );
    assert_eq!(armed, Err(Kept::CopySavedInside));
    assert!(!is_armed(&fixture.project));
    forget_session(&fixture.project);
    arm(
        &fixture.project,
        fixture.share.clone(),
        fixture.file.clone(),
        fingerprint,
    )
    .unwrap();
    assert!(is_armed(&fixture.project));
    disarm(&fixture.project);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn c17_c19_c20_nothing_armed_moves_nothing() {
    let fixture = Fixture::new(Kind::Studio).await;
    let before = snapshot(&fixture.project);
    assert_eq!(
        trash_armed_after_close(fixture.project.clone(), fixture.env()).await,
        None
    );

    fixture.arm_now();
    disarm(&fixture.project);
    assert_eq!(
        trash_armed_after_close(fixture.project.clone(), fixture.env()).await,
        None
    );

    fixture.arm_now();
    disarm(&fixture.project);
    assert!(!is_armed(&fixture.project));
    assert_eq!(
        trash_armed_after_close(fixture.project.clone(), fixture.env()).await,
        None
    );
    assert_untouched(&fixture.project, &before, &fixture.calls());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn c18_turning_the_setting_off_before_close_keeps_the_recording() {
    let fixture = Fixture::new(Kind::Studio).await;
    fixture.arm_now();
    fixture.enabled.store(false, Ordering::SeqCst);
    let before = snapshot(&fixture.project);
    let result = trash_armed_after_close(fixture.project.clone(), fixture.env()).await;
    assert_eq!(result, Some(Cleanup::Off));
    assert_untouched(&fixture.project, &before, &fixture.calls());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn c21_arming_writes_nothing_and_does_not_survive_a_relaunch() {
    let fixture = Fixture::new(Kind::Studio).await;
    let app_data = fixture.drive_dir.parent().unwrap().to_path_buf();
    let project_before = snapshot(&fixture.project);
    let app_data_before = snapshot(&app_data);
    fixture.arm_now();
    assert_eq!(snapshot(&fixture.project), project_before);
    assert_eq!(snapshot(&app_data), app_data_before);
    armed().remove(&session_key(&fixture.project));
    copied_inside().remove(&session_key(&fixture.project));
    assert_eq!(
        trash_armed_after_close(fixture.project.clone(), fixture.env()).await,
        None
    );
    assert_untouched(&fixture.project, &project_before, &fixture.calls());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn c22_c28_cancel_at_each_checkpoint_keeps_the_recording() {
    let fixture = Fixture::new(Kind::Instant).await;
    let saved = fixture.saved();
    let cancel = saved.cancel.clone();
    let mut env = fixture.env();
    env.rules_wait = Arc::new(move |_| {
        cancel.store(true, Ordering::SeqCst);
        Box::pin(async {})
    });
    let reads = fixture.fake.record_reads(&fixture.share.file_id);
    fixture.expect_kept(saved, &env, Kept::Cancelled).await;
    assert_eq!(fixture.fake.record_reads(&fixture.share.file_id), reads);

    let saved = fixture.saved();
    let cancel = saved.cancel.clone();
    let mut env = fixture.env();
    env.rules_active = Arc::new(move |_| {
        cancel.store(true, Ordering::SeqCst);
        false
    });
    fixture.expect_kept(saved, &env, Kept::Cancelled).await;
    assert_eq!(fixture.fake.record_reads(&fixture.share.file_id), reads);
    assert_eq!(kept_message(&Kept::Cancelled), None);
    assert_eq!(
        kept_message(&Kept::NotVerified(VerifyError::Cancelled)),
        None
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn c28_cancel_right_before_the_move_keeps_the_recording() {
    let fixture = Fixture::new(Kind::Instant).await;
    let env = fixture.env();
    let saved = fixture.saved();
    saved.cancel.store(true, Ordering::SeqCst);
    let before = snapshot(&fixture.project);
    let result = move_saved_to_trash(fixture.hold(), &saved, &env).await;
    assert_eq!(result, Err(Cleanup::Kept(Kept::Cancelled)));
    assert_untouched(&fixture.project, &before, &fixture.calls());
    fixture.assert_released();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn c26_c27_an_edit_between_render_and_arming_stops_arming() {
    let fixture = Fixture::new(Kind::Studio).await;
    let edits: [(&str, Option<&[u8]>); 3] = [
        ("captions.json", Some(b"{\"segments\":[1]}")),
        ("project-config.json", Some(b"{\"cursor\":3}")),
        ("captions.json", None),
    ];
    for (name, contents) in edits {
        let path = fixture.project.join(name);
        if contents.is_none() {
            std::fs::rename(&path, fixture.root.path().join("captions.json")).unwrap();
        }
        let fingerprint = edit_fingerprint(&fixture.project).unwrap();
        match contents {
            Some(bytes) => std::fs::write(&path, bytes).unwrap(),
            None => std::fs::write(&path, b"{\"created\":true}").unwrap(),
        }
        let armed = arm(
            &fixture.project,
            fixture.share.clone(),
            fixture.file.clone(),
            fingerprint,
        );
        assert_eq!(armed, Err(Kept::EditedAfterSave), "{name}");
        assert!(!is_armed(&fixture.project), "{name}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn c26_captions_changed_after_arming_keeps_the_recording() {
    let fixture = Fixture::new(Kind::Studio).await;
    fixture.arm_now();
    std::fs::write(fixture.project.join("captions.json"), b"{\"segments\":[2]}").unwrap();
    let before = snapshot(&fixture.project);
    let result = trash_armed_after_close(fixture.project.clone(), fixture.env()).await;
    assert_eq!(result, Some(Cleanup::Kept(Kept::EditedAfterSave)));
    assert_untouched(&fixture.project, &before, &fixture.calls());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn c29_an_unusable_upload_lock_folder_keeps_the_recording() {
    let fixture = Fixture::new(Kind::Instant).await;
    let locks = fixture.recordings.join(".upload-locks");
    if locks.is_dir() {
        std::fs::rename(&locks, fixture.root.path().join("old-locks")).unwrap();
    }
    std::fs::write(&locks, b"a plain file").unwrap();
    assert!(cap_recording::upload_resume::UploadLock::acquire(&fixture.project).is_err());
    fixture
        .expect_kept(fixture.saved(), &fixture.env(), Kept::InUse)
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn c30_a_rule_that_starts_after_the_guards_keeps_the_recording() {
    let fixture = Fixture::new(Kind::Instant).await;
    fixture.active.store(true, Ordering::SeqCst);
    fixture
        .expect_kept(fixture.saved(), &fixture.env(), Kept::InUse)
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn c32_a_second_cleanup_of_the_same_folder_finds_it_gone() {
    let fixture = Fixture::new(Kind::Instant).await;
    fixture.expect_trashed().await;
    assert_eq!(
        trash_saved(fixture.saved(), &fixture.env()).await,
        Cleanup::Gone
    );
    assert_eq!(notice(&Cleanup::Gone, "Demo"), None);
    assert_eq!(fixture.calls().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn p1_an_instant_recording_moves_to_the_trash_once() {
    let fixture = Fixture::new(Kind::Instant).await;
    assert!(fixture.listed().contains(&fixture.project));
    fixture.expect_trashed().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn p2_a_studio_recording_from_the_overlay_moves_once() {
    let fixture = Fixture::new(Kind::Studio).await;
    fixture.expect_trashed().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn p3_an_armed_editor_moves_once_on_close() {
    let fixture = Fixture::new(Kind::Studio).await;
    fixture.arm_now();
    let canonical = fixture.canonical();
    let result = trash_armed_after_close(fixture.project.clone(), fixture.env()).await;
    assert_eq!(result, Some(Cleanup::Trashed));
    assert_eq!(fixture.calls(), [canonical]);
    assert_eq!(
        trash_armed_after_close(fixture.project.clone(), fixture.env()).await,
        None
    );
    assert_eq!(fixture.calls().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn p4_p5_put_back_restores_the_recording_and_its_drive_file() {
    let mut fixture = Fixture::new(Kind::Instant).await;
    let link = fixture.share.web_view_link.clone();
    fixture.expect_trashed().await;
    std::fs::rename(fixture.in_trash(), &fixture.project).unwrap();
    let restored = crate::library::list_recordings_in(std::slice::from_ref(&fixture.recordings));
    let item = restored
        .iter()
        .find(|item| item.path == fixture.project)
        .expect("Put Back lists the recording again");
    assert_eq!(item.sharing.as_deref(), Some(link.as_str()));

    let sessions = fixture.fake.sessions_started();
    let again = fixture.share_again().await;
    assert!(again.reused);
    assert_eq!(again.file_id, fixture.share.file_id);
    assert_eq!(fixture.fake.sessions_started(), sessions);
    fixture.share = again;
    fixture.calls.lock().unwrap().clear();
    fixture.expect_trashed().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn p6_a_reused_share_that_cannot_be_made_public_is_kept() {
    let mut fixture = Fixture::new(Kind::Instant).await;
    fixture.set_sidecar(|sidecar| sidecar.public = false);
    fixture.fake.push_fault(Fault::PermissionStatus {
        status: 403,
        reason: "sharingRateLimitExceeded",
    });
    fixture.share = fixture.share_again().await;
    assert!(fixture.share.reused);
    assert!(matches!(
        fixture.share.visibility,
        LinkVisibility::Private(_)
    ));
    fixture
        .expect_kept(fixture.saved(), &fixture.env(), Kept::Private)
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_editor_pre_check_proves_without_guards_or_a_move() {
    let fixture = Fixture::new(Kind::Studio).await;
    let _editor = crate::library::ProjectOpenInEditor::begin(&fixture.project).unwrap();
    let before = snapshot(&fixture.project);
    let proof = check_saved(
        &fixture.project,
        &fixture.file,
        &fixture.share,
        &fixture.env(),
    )
    .await
    .expect("the copy on the fake matches");
    assert_eq!(proof.file_id, fixture.share.file_id);
    let mut private = fixture.share.clone();
    private.visibility = LinkVisibility::Private(crate::gdrive::PrivateReason::RateLimited);
    assert_eq!(
        check_saved(&fixture.project, &fixture.file, &private, &fixture.env()).await,
        Err(Kept::Private)
    );
    assert_untouched(&fixture.project, &before, &fixture.calls());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_missing_drive_account_keeps_the_recording() {
    let fixture = Fixture::new(Kind::Instant).await;
    let mut env = fixture.env();
    env.drive_dir = fixture.root.path().join("no-account");
    let kept = Kept::NotVerified(VerifyError::Drive(DriveError::NotConnected));
    fixture.expect_kept(fixture.saved(), &env, kept).await;
}

#[test]
fn every_kept_reason_but_cancel_says_why() {
    let reasons = [
        Kept::Private,
        Kept::NotVerified(VerifyError::SidecarMissing),
        Kept::NotVerified(VerifyError::SidecarMismatch("public")),
        Kept::NotVerified(VerifyError::LocalUnreadable("gone".into())),
        Kept::NotVerified(VerifyError::LocalChanged),
        Kept::NotVerified(VerifyError::RemoteMissing),
        Kept::NotVerified(VerifyError::RemoteTrashed),
        Kept::NotVerified(VerifyError::SizeMismatch {
            local: 1,
            remote: None,
        }),
        Kept::NotVerified(VerifyError::ChecksumMissing),
        Kept::NotVerified(VerifyError::ChecksumMismatch),
        Kept::NotVerified(VerifyError::Drive(DriveError::Offline)),
        Kept::NotVerified(VerifyError::Drive(DriveError::NotConnected)),
        Kept::EditedAfterSave,
        Kept::CopySavedInside,
        Kept::OpenInEditor,
        Kept::InUse,
        Kept::NotComplete,
        Kept::Recovered,
        Kept::CapUploadPending,
        Kept::NotInRecordings,
        Kept::TrashFailed("no trash".into()),
    ];
    for kept in reasons {
        let message = kept_message(&kept).unwrap_or_else(|| panic!("{kept:?} says why"));
        assert!(!message.trim().is_empty(), "{kept:?}");
    }
    assert!(
        kept_message(&Kept::NotVerified(VerifyError::Drive(
            DriveError::NotConnected
        )))
        .unwrap()
        .contains(&DriveError::NotConnected.to_string())
    );
    assert!(trashed_message("Demo").contains("Demo"));
}

#[test]
fn snapshots_see_every_change() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("Demo.cap");
    std::fs::create_dir_all(dir.join("content")).unwrap();
    std::fs::write(dir.join("content/output.mp4"), b"one").unwrap();
    let before: Snapshot = snapshot(&dir);
    std::fs::write(dir.join("content/output.mp4"), b"two").unwrap();
    assert_ne!(snapshot(&dir), before);
}

fn moved_away(fixture: &Fixture) -> PathBuf {
    fixture.root.path().join("deleted-elsewhere.cap")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r1_a_studio_recording_whose_stop_took_the_real_recovery_lock_moves_once() {
    let fixture = Fixture::new(Kind::Studio).await;
    assert!(!RecoveryManager::remux_if_needed(&fixture.project).unwrap());
    assert!(fixture.project.join(RECOVERY_LOCK).is_file());
    fixture.expect_trashed().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r2_an_instant_recording_whose_lock_was_taken_by_a_scan_and_an_open_moves_once() {
    let fixture = Fixture::new(Kind::Instant).await;
    assert!(RecoveryManager::inspect_recording(&fixture.project).is_none());
    RecoveryManager::restore_interrupted_recovery(&fixture.project).unwrap();
    assert!(fixture.project.join(RECOVERY_LOCK).is_file());
    fixture.expect_trashed().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r3_a_recording_with_no_lock_file_yet_still_moves_once() {
    let fixture = Fixture::new(Kind::Instant).await;
    std::fs::rename(
        fixture.project.join(RECOVERY_LOCK),
        fixture.root.path().join("old.lock"),
    )
    .unwrap();
    fixture.expect_trashed().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r4_a_recovery_lock_that_cannot_be_taken_keeps_the_recording_as_in_use() {
    let fixture = Fixture::new(Kind::Instant).await;
    let recovery = RecoveryHold::acquire(&fixture.project).unwrap();
    assert!(RecoveryManager::restore_interrupted_recovery(&fixture.project).is_err());
    fixture
        .expect_kept(fixture.saved(), &fixture.env(), Kept::InUse)
        .await;
    drop(recovery);

    std::fs::write(fixture.project.join(RECOVERY_LOCK), b"not empty").unwrap();
    fixture
        .expect_kept(fixture.saved(), &fixture.env(), Kept::InUse)
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r5_no_recovery_can_start_while_the_folder_moves() {
    let fixture = Fixture::new(Kind::Studio).await;
    let refused = Arc::new(AtomicBool::new(false));
    let seen = refused.clone();
    let calls = fixture.calls.clone();
    let trash_dir = fixture.trash_dir.clone();
    let mut env = fixture.env();
    env.trash = Arc::new(move |path: &Path| {
        calls.lock().unwrap().push(path.to_path_buf());
        seen.store(
            RecoveryManager::restore_interrupted_recovery(path).is_err(),
            Ordering::SeqCst,
        );
        move_into(&trash_dir, path)
    });
    assert_eq!(trash_saved(fixture.saved(), &env).await, Cleanup::Trashed);
    assert!(refused.load(Ordering::SeqCst));
    assert_eq!(fixture.calls().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn s1_the_setting_turned_off_during_the_rules_wait_keeps_the_recording_silently() {
    let fixture = Fixture::new(Kind::Instant).await;
    let enabled = fixture.enabled.clone();
    let mut env = fixture.env();
    env.rules_wait = Arc::new(move |_| {
        enabled.store(false, Ordering::SeqCst);
        Box::pin(async {})
    });
    let reads = fixture.fake.record_reads(&fixture.share.file_id);
    let before = snapshot(&fixture.project);
    let result = trash_saved(fixture.saved(), &env).await;
    assert_eq!(result, Cleanup::Off);
    assert_eq!(notice(&result, "Demo"), None);
    assert_untouched(&fixture.project, &before, &fixture.calls());
    assert_eq!(fixture.fake.record_reads(&fixture.share.file_id), reads);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn s2_the_setting_turned_off_during_the_proof_keeps_the_recording_silently() {
    let fixture = Fixture::new(Kind::Instant).await;
    let enabled = fixture.enabled.clone();
    fixture
        .fake
        .on_record_read(move || enabled.store(false, Ordering::SeqCst));
    let reads = fixture.fake.record_reads(&fixture.share.file_id);
    let before = snapshot(&fixture.project);
    let result = trash_saved(fixture.saved(), &fixture.env()).await;
    assert_eq!(result, Cleanup::Off);
    assert_eq!(notice(&result, "Demo"), None);
    assert_untouched(&fixture.project, &before, &fixture.calls());
    assert_eq!(fixture.fake.record_reads(&fixture.share.file_id), reads + 1);
    fixture.assert_released();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn s3_the_setting_is_read_again_right_before_the_one_trash_call() {
    let fixture = Fixture::new(Kind::Instant).await;
    let asked_on_trash_thread = Arc::new(AtomicBool::new(false));
    let asked = asked_on_trash_thread.clone();
    let mut env = fixture.env();
    env.enabled = Arc::new(move || {
        let on_trash_thread = std::thread::current().name() == Some("cap-drive-trash");
        asked.fetch_or(on_trash_thread, Ordering::SeqCst);
        !on_trash_thread
    });
    let before = snapshot(&fixture.project);
    let result = trash_saved(fixture.saved(), &env).await;
    assert_eq!(result, Cleanup::Off);
    assert!(asked_on_trash_thread.load(Ordering::SeqCst));
    assert_untouched(&fixture.project, &before, &fixture.calls());
    fixture.assert_released();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn s4_cancel_found_right_before_the_one_trash_call_keeps_the_recording() {
    let fixture = Fixture::new(Kind::Instant).await;
    let saved = fixture.saved();
    let cancel = saved.cancel.clone();
    let mut env = fixture.env();
    env.enabled = Arc::new(move || {
        if std::thread::current().name() == Some("cap-drive-trash") {
            cancel.store(true, Ordering::SeqCst);
        }
        true
    });
    fixture.expect_kept(saved, &env, Kept::Cancelled).await;
}

#[test]
fn s5_the_cleanup_runs_only_with_the_setting_on_and_google_drive_chosen() {
    let cases = [
        (
            r#"{"general_settings":{"driveTrashAfterSave":true,"shareLinkProvider":"googleDrive"}}"#,
            cfg!(target_os = "macos"),
        ),
        (
            r#"{"general_settings":{"driveTrashAfterSave":true,"shareLinkProvider":"cap"}}"#,
            false,
        ),
        (
            r#"{"general_settings":{"driveTrashAfterSave":true}}"#,
            false,
        ),
        (
            r#"{"general_settings":{"driveTrashAfterSave":false,"shareLinkProvider":"googleDrive"}}"#,
            false,
        ),
    ];
    for (contents, on) in cases {
        let _store = TestStore::with(contents);
        assert_eq!(cleanup_enabled(), on, "{contents}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn s6_switching_to_cap_server_before_or_during_the_cleanup_keeps_the_recording() {
    let fixture = Fixture::new(Kind::Instant).await;
    let reads = fixture.fake.record_reads(&fixture.share.file_id);
    let before = snapshot(&fixture.project);

    fixture.drive.store(false, Ordering::SeqCst);
    assert_eq!(
        trash_saved(fixture.saved(), &fixture.env()).await,
        Cleanup::Off
    );
    fixture.drive.store(true, Ordering::SeqCst);

    let drive = fixture.drive.clone();
    let mut env = fixture.env();
    env.rules_wait = Arc::new(move |_| {
        drive.store(false, Ordering::SeqCst);
        Box::pin(async {})
    });
    assert_eq!(trash_saved(fixture.saved(), &env).await, Cleanup::Off);
    assert_eq!(fixture.fake.record_reads(&fixture.share.file_id), reads);
    fixture.drive.store(true, Ordering::SeqCst);

    let drive = fixture.drive.clone();
    fixture
        .fake
        .on_record_read(move || drive.store(false, Ordering::SeqCst));
    assert_eq!(
        trash_saved(fixture.saved(), &fixture.env()).await,
        Cleanup::Off
    );
    assert_untouched(&fixture.project, &before, &fixture.calls());

    fixture.drive.store(true, Ordering::SeqCst);
    fixture.expect_trashed().await;
}

#[cfg(unix)]
fn wait_for_the_recovery_lock(lock: &Path) {
    use std::os::fd::AsRawFd;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(lock)
        .unwrap();
    assert_eq!(unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) }, 0);
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t1_a_dropped_cleanup_keeps_every_guard_until_the_trash_call_returns() {
    let fixture = Fixture::new(Kind::Instant).await;
    let (reached_tx, reached_rx) = std::sync::mpsc::channel::<()>();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let gate = Arc::new(Mutex::new(Some((reached_tx, release_rx))));
    let calls = fixture.calls.clone();
    let mut env = fixture.env();
    env.trash = Arc::new(move |path: &Path| {
        calls.lock().unwrap().push(path.to_path_buf());
        if let Some((reached, release)) = gate.lock().unwrap().take() {
            reached.send(()).unwrap();
            release.recv().unwrap();
        }
        Ok(())
    });
    let saved = fixture.saved();
    let task = tokio::spawn(async move { trash_saved(saved, &env).await });
    tokio::task::spawn_blocking(move || reached_rx.recv())
        .await
        .unwrap()
        .unwrap();
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());

    fixture.assert_held();
    assert!(crate::gdrive::share_in_flight(&fixture.project));

    let lock = fixture.project.join(RECOVERY_LOCK);
    tokio::task::spawn_blocking(move || {
        release_tx.send(()).unwrap();
        wait_for_the_recovery_lock(&lock);
    })
    .await
    .unwrap();
    assert!(!crate::gdrive::share_in_flight(&fixture.project));
    assert!(ShareSlot::claim(&fixture.project).is_some());
    assert!(UploadLock::acquire(&fixture.project).is_ok());
    assert_eq!(fixture.calls(), [fixture.canonical()]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn g1_a_folder_a_rule_removed_during_the_wait_is_gone_not_misreported() {
    let fixture = Fixture::new(Kind::Instant).await;
    let (project, elsewhere) = (fixture.project.clone(), moved_away(&fixture));
    let mut env = fixture.env();
    env.rules_wait = Arc::new(move |_| {
        std::fs::rename(&project, &elsewhere).unwrap();
        Box::pin(async {})
    });
    let before = snapshot(&fixture.project);
    let result = trash_saved(fixture.saved(), &env).await;
    assert_eq!(result, Cleanup::Gone);
    assert_eq!(notice(&result, "Demo"), None);
    assert_untouched(&moved_away(&fixture), &before, &fixture.calls());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn g2_a_folder_removed_during_the_proof_is_gone_not_misreported() {
    let fixture = Fixture::new(Kind::Instant).await;
    let (project, elsewhere) = (fixture.project.clone(), moved_away(&fixture));
    fixture
        .fake
        .on_record_read(move || std::fs::rename(&project, &elsewhere).unwrap());
    let before = snapshot(&fixture.project);
    let result = trash_saved(fixture.saved(), &fixture.env()).await;
    assert_eq!(result, Cleanup::Gone);
    assert_untouched(&moved_away(&fixture), &before, &fixture.calls());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn f9_a_second_cleanup_while_the_first_waits_says_nothing() {
    let fixture = Fixture::new(Kind::Instant).await;
    let canonical = fixture.canonical();
    let (wait, reached, gate) = gated_rules();
    let mut env = fixture.env();
    env.rules_wait = wait;
    let saved = fixture.saved();
    let first = tokio::spawn(async move { trash_saved(saved, &env).await });
    reached.await.unwrap();
    let second = trash_saved(fixture.saved(), &fixture.env()).await;
    assert_eq!(second, Cleanup::Kept(Kept::Cancelled));
    assert_eq!(notice(&second, "Demo"), None);
    assert!(fixture.calls().is_empty());
    gate.send(()).unwrap();
    assert_eq!(first.await.unwrap(), Cleanup::Trashed);
    assert_eq!(fixture.calls(), [canonical]);
}

#[test]
fn d1_a_refused_claim_takes_nothing_and_leaves_the_first_claim_held() {
    let root = tempfile::tempdir().unwrap();
    let project = root.path().join("Demo.cap");
    std::fs::create_dir_all(&project).unwrap();
    let (done, finished) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let first = Running::claim(&project).expect("the first cleanup runs");
        let second = Running::claim(&project).is_none();
        let third = Running::claim(&project).is_none();
        drop(first);
        let again = Running::claim(&project).is_some();
        let _ = done.send((second, third, again));
    });
    let outcome = finished
        .recv_timeout(Duration::from_secs(10))
        .expect("a refused claim must never wait on the lock it holds");
    assert_eq!(outcome, (true, true, true));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn m4_a_live_recording_never_has_its_recovery_lock_created_by_the_cleanup() {
    let fixture = Fixture::new(Kind::Studio).await;
    let lock = fixture.project.join(RECOVERY_LOCK);
    std::fs::rename(&lock, fixture.root.path().join("old.lock")).unwrap();
    let _recording = crate::library::RecordingInProgress::begin(&fixture.project);
    fixture
        .expect_kept(fixture.saved(), &fixture.env(), Kept::InUse)
        .await;
    assert!(lock.symlink_metadata().is_err());
}

#[cfg(unix)]
type MakeMarker = fn(&Path);

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn m3_a_recovery_publication_marker_in_any_form_keeps_the_recording_as_recovered() {
    let fixture = Fixture::new(Kind::Studio).await;
    let marker = fixture.project.join(".recovery-publication.json");
    let aside = fixture.root.path().join("aside");
    std::fs::create_dir_all(&aside).unwrap();
    let forms: [(&str, MakeMarker); 5] = [
        ("a marker with content", |marker| {
            std::fs::write(marker, b"{\"phase\":\"publishing\"}").unwrap()
        }),
        ("an empty marker", |marker| {
            std::fs::write(marker, b"").unwrap()
        }),
        ("a folder", |marker| std::fs::create_dir(marker).unwrap()),
        ("a link to nothing", |marker| {
            std::os::unix::fs::symlink("missing.json", marker).unwrap()
        }),
        ("a link to a file", |marker| {
            std::os::unix::fs::symlink("recording-meta.json", marker).unwrap()
        }),
    ];
    for (index, (form, make)) in forms.into_iter().enumerate() {
        make(&marker);
        let before = snapshot(&fixture.project);
        assert_eq!(
            trash_saved(fixture.saved(), &fixture.env()).await,
            Cleanup::Kept(Kept::Recovered),
            "{form}"
        );
        assert_untouched(&fixture.project, &before, &fixture.calls());
        std::fs::rename(&marker, aside.join(index.to_string())).unwrap();
    }
    fixture.expect_trashed().await;
}

fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), &target).unwrap();
        }
    }
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn m2_a_look_alike_folder_swapped_in_after_the_proof_is_never_moved() {
    let fixture = Fixture::new(Kind::Instant).await;
    let look_alike = fixture.root.path().join("look-alike.cap");
    copy_tree(&fixture.project, &look_alike);
    let original = moved_away(&fixture);
    let swap = Arc::new(Mutex::new(Some((
        fixture.project.clone(),
        original.clone(),
        look_alike.clone(),
    ))));
    let mut env = fixture.env();
    env.enabled = Arc::new(move || {
        if std::thread::current().name() == Some("cap-drive-trash")
            && let Some((project, original, look_alike)) = swap.lock().unwrap().take()
        {
            std::fs::rename(&project, &original).unwrap();
            std::fs::rename(&look_alike, &project).unwrap();
        }
        true
    });
    let before = snapshot(&fixture.project);
    let look_alike_before = snapshot(&look_alike);
    let result = trash_saved(fixture.saved(), &env).await;
    assert_eq!(result, Cleanup::Kept(Kept::NotInRecordings));
    assert_untouched(&original, &before, &fixture.calls());
    assert_untouched(&fixture.project, &look_alike_before, &fixture.calls());
    assert!(fixture.trash_dir.read_dir().unwrap().next().is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn h1_a_cleanup_aborted_during_the_rules_wait_lets_go_of_its_claim() {
    let fixture = Fixture::new(Kind::Instant).await;
    let (wait, reached, _gate) = gated_rules();
    let mut env = fixture.env();
    env.rules_wait = wait;
    let saved = fixture.saved();
    let before = snapshot(&fixture.project);
    let task = tokio::spawn(async move { trash_saved(saved, &env).await });
    reached.await.unwrap();
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    assert!(Running::claim(&fixture.project).is_some());
    assert_untouched(&fixture.project, &before, &fixture.calls());
    fixture.assert_released();
    fixture.expect_trashed().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn h2_a_cleanup_aborted_during_the_proof_lets_go_of_its_claim() {
    let fixture = Fixture::new(Kind::Instant).await;
    let (reached_tx, reached_rx) = std::sync::mpsc::channel::<()>();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    fixture.fake.on_record_read(move || {
        let _ = reached_tx.send(());
        let _ = release_rx.recv();
    });
    let saved = fixture.saved();
    let env = fixture.env();
    let before = snapshot(&fixture.project);
    let task = tokio::spawn(async move { trash_saved(saved, &env).await });
    tokio::task::spawn_blocking(move || reached_rx.recv())
        .await
        .unwrap()
        .unwrap();
    task.abort();
    let aborted = task.await.unwrap_err().is_cancelled();
    let free = Running::claim(&fixture.project).is_some();
    release_tx.send(()).unwrap();
    assert!(aborted);
    assert!(free);
    assert_untouched(&fixture.project, &before, &fixture.calls());
    fixture.assert_released();
    fixture.expect_trashed().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn h3_a_cleanup_that_panics_right_after_the_proof_lets_go_of_its_claim() {
    let fixture = Fixture::new(Kind::Instant).await;
    let proved = Arc::new(AtomicBool::new(false));
    let read = proved.clone();
    fixture
        .fake
        .on_record_read(move || read.store(true, Ordering::SeqCst));
    let mut env = fixture.env();
    env.enabled = Arc::new(move || {
        assert!(
            !proved.load(Ordering::SeqCst),
            "the cleanup panics right after the proof"
        );
        true
    });
    let saved = fixture.saved();
    let before = snapshot(&fixture.project);
    let task = tokio::spawn(async move { trash_saved(saved, &env).await });
    assert!(task.await.unwrap_err().is_panic());
    assert!(Running::claim(&fixture.project).is_some());
    assert_untouched(&fixture.project, &before, &fixture.calls());
    fixture.assert_released();
    fixture.expect_trashed().await;
}

#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Captured {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Captured {
    fn lines(&self) -> Vec<String> {
        String::from_utf8(self.0.lock().unwrap().clone())
            .unwrap()
            .lines()
            .filter(|line| line.contains("gdrive::cleanup:"))
            .map(|line| line.trim().to_string())
            .collect()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn o1_every_cleanup_leaves_one_outcome_line_and_one_before_the_move() {
    let fixture = Fixture::new(Kind::Instant).await;
    let captured = Captured::default();
    let writer = captured.clone();
    let _logging = tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .with_ansi(false)
            .without_time()
            .with_writer(move || writer.clone())
            .finish(),
    );
    let line = |text: &str| {
        [
            "INFO cap_gpui::gdrive::cleanup: Drive cleanup of Demo.cap: ",
            text,
        ]
        .concat()
    };

    fixture.enabled.store(false, Ordering::SeqCst);
    assert_eq!(
        trash_saved(fixture.saved(), &fixture.env()).await,
        Cleanup::Off
    );
    fixture.enabled.store(true, Ordering::SeqCst);

    let mut private = fixture.saved();
    private.share.visibility = LinkVisibility::Private(crate::gdrive::PrivateReason::RateLimited);
    fixture
        .expect_kept(private, &fixture.env(), Kept::Private)
        .await;

    let first = Running::claim(&fixture.project).unwrap();
    fixture
        .expect_kept(fixture.saved(), &fixture.env(), Kept::Cancelled)
        .await;
    drop(first);

    fixture.expect_trashed().await;
    assert_eq!(
        trash_saved(fixture.saved(), &fixture.env()).await,
        Cleanup::Gone
    );

    let lines = captured.lines();
    for text in &lines {
        assert!(!text.contains(&fixture.share.web_view_link), "{text}");
        assert!(!text.contains("me@example.com"), "{text}");
    }
    let checked = [
        "the Drive copy ",
        &fixture.share.file_id,
        " is checked; asking to move the recording to the Trash",
    ]
    .concat();
    assert_eq!(
        lines,
        [
            line("not run: the setting is off or Google Drive is not chosen"),
            line("kept: the link is not public"),
            line("kept: another cleanup of this recording is already running"),
            line(&checked),
            line("moved to the Trash"),
            line("nothing to move: the folder is gone"),
        ]
    );
}
