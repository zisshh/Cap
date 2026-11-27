use std::{
    fs,
    future::Future,
    net::TcpListener,
    path::PathBuf,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    time::{Duration, SystemTime},
};

use cap_gdrive::{
    CHUNK_ALIGN, DriveError, DriveShare, Endpoints, LinkVisibility, PrivateReason,
    ShareFileRequest, StaticToken, TokenSource, UploadOptions,
    api::DriveHttp,
    fake::{FAKE_EMAIL, FakeGoogle, Fault, Misreport},
    share_file,
    sidecar::{self, Sidecar},
    verify::{
        HASH_BUFFER, UploadProof, VerifyError, VerifyOptions, VerifyRequest, check_sidecar,
        md5_file, md5_hex, verify_upload,
    },
};
use md5::{Digest, Md5};

const SOURCE: &str = "content/output.mp4";

type FieldEdit = (&'static str, fn(&mut Sidecar));
const TOTAL: usize = 2 * CHUNK_ALIGN + 4_321;

fn pattern(len: usize, seed: usize) -> Vec<u8> {
    (0..len).map(|i| ((i * 31 + seed) % 251) as u8).collect()
}

fn hex_of(bytes: &[u8]) -> String {
    Md5::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn upload_options() -> UploadOptions {
    UploadOptions {
        chunk_size: 2 * CHUNK_ALIGN,
        max_attempts: 3,
        backoff_base: Duration::ZERO,
        backoff_max: Duration::ZERO,
    }
}

fn verify_options() -> VerifyOptions {
    VerifyOptions {
        checksum_attempts: 3,
        checksum_wait: Duration::ZERO,
    }
}

fn closed_port_endpoints() -> Endpoints {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);
    Endpoints::local(&format!("http://{addr}"))
}

struct Project {
    _root: tempfile::TempDir,
    dir: PathBuf,
    file: PathBuf,
    bytes: Vec<u8>,
}

impl Project {
    fn new(len: usize) -> Self {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("recording.cap");
        fs::create_dir_all(dir.join("content")).unwrap();
        let file = dir.join(SOURCE);
        let bytes = pattern(len, 7);
        fs::write(&file, &bytes).unwrap();
        Self {
            _root: root,
            dir,
            file,
            bytes,
        }
    }

    fn request(&self) -> ShareFileRequest<'_> {
        ShareFileRequest {
            file: &self.file,
            sidecar_dir: &self.dir,
            name: "My recording",
            description: None,
            folder_name: "Cap",
            known_folder_id: None,
            account_email: Some(FAKE_EMAIL),
            options: upload_options(),
        }
    }

    fn sidecar(&self) -> Sidecar {
        sidecar::load(&self.dir).expect("a sidecar")
    }

    fn modified(&self) -> SystemTime {
        fs::metadata(&self.file).unwrap().modified().unwrap()
    }

    fn set_modified(&self, time: SystemTime) {
        fs::OpenOptions::new()
            .write(true)
            .open(&self.file)
            .unwrap()
            .set_modified(time)
            .unwrap();
    }

    fn snapshot(&self) -> (Vec<u8>, SystemTime, Vec<u8>) {
        (
            fs::read(&self.file).unwrap(),
            self.modified(),
            fs::read(sidecar::path_in(&self.dir)).unwrap(),
        )
    }
}

struct CountingTokens {
    forced: AtomicUsize,
}

impl TokenSource for CountingTokens {
    fn access_token(
        &self,
        force_refresh: bool,
    ) -> impl Future<Output = Result<String, DriveError>> + Send {
        if force_refresh {
            self.forced.fetch_add(1, Ordering::SeqCst);
        }
        std::future::ready(Ok(if force_refresh { "fresh" } else { "stale" }.to_string()))
    }
}

struct CancellingTokens<'a> {
    cancel: &'a AtomicBool,
}

impl TokenSource for CancellingTokens<'_> {
    fn access_token(
        &self,
        _force_refresh: bool,
    ) -> impl Future<Output = Result<String, DriveError>> + Send {
        self.cancel.store(true, Ordering::SeqCst);
        std::future::ready(Ok("token".to_string()))
    }
}

fn token() -> StaticToken {
    StaticToken("token".into())
}

async fn shared(fake: &FakeGoogle, len: usize) -> (Project, DriveShare) {
    let project = Project::new(len);
    let http = DriveHttp::new().unwrap();
    let share = share_file(
        &http,
        &fake.endpoints(),
        &token(),
        project.request(),
        &|_| {},
        &AtomicBool::new(false),
    )
    .await
    .unwrap();
    assert_eq!(share.visibility, LinkVisibility::Public);
    (project, share)
}

async fn verify_with<T: TokenSource>(
    endpoints: &Endpoints,
    tokens: &T,
    project: &Project,
    share: &DriveShare,
    cancel: &AtomicBool,
) -> Result<UploadProof, VerifyError> {
    let http = DriveHttp::new().unwrap();
    verify_upload(
        &http,
        endpoints,
        tokens,
        VerifyRequest {
            sidecar_dir: &project.dir,
            file: &project.file,
            share,
            options: verify_options(),
        },
        cancel,
    )
    .await
}

async fn verify(
    fake: &FakeGoogle,
    project: &Project,
    share: &DriveShare,
) -> Result<UploadProof, VerifyError> {
    verify_with(
        &fake.endpoints(),
        &token(),
        project,
        share,
        &AtomicBool::new(false),
    )
    .await
}

fn the_bytes_on_drive(fake: &FakeGoogle, file_id: &str) -> Vec<u8> {
    fake.files()
        .into_iter()
        .find(|file| file.id == file_id)
        .expect("the uploaded file")
        .bytes
}

#[tokio::test]
async fn v1_an_exact_match_is_proved_with_one_record_read() {
    let fake = FakeGoogle::start();
    let (project, share) = shared(&fake, TOTAL).await;
    let before = project.snapshot();
    let requests_before = fake.requests().len();

    let proof = verify(&fake, &project, &share).await.unwrap();

    assert_eq!(proof.file_id, share.file_id);
    assert_eq!(proof.source, SOURCE);
    assert_eq!(proof.local.size, TOTAL as u64);
    assert_eq!(
        proof.local.md5_hex,
        hex_of(&the_bytes_on_drive(&fake, &share.file_id))
    );
    assert_eq!(proof.local.md5_hex, hex_of(&project.bytes));
    assert_eq!(proof.local.modified_ms, project.sidecar().modified_ms);
    assert_eq!(fake.record_reads(&share.file_id), 1);
    let after: Vec<_> = fake.requests().split_off(requests_before);
    assert_eq!(after.len(), 1);
    assert!(after.iter().all(|request| request.method == "GET"));
    assert_eq!(
        after[0].path(),
        format!("/drive/v3/files/{}", share.file_id)
    );
    assert_eq!(
        after[0].query("fields").as_deref(),
        Some("id,size,md5Checksum,trashed")
    );
    assert_eq!(project.snapshot(), before);
    assert!(fake.files().iter().all(|file| !file.trashed));
}

#[tokio::test]
async fn v1_a_reused_upload_is_proved_too() {
    let fake = FakeGoogle::start();
    let (project, _) = shared(&fake, TOTAL).await;
    let http = DriveHttp::new().unwrap();
    let again = share_file(
        &http,
        &fake.endpoints(),
        &token(),
        project.request(),
        &|_| {},
        &AtomicBool::new(false),
    )
    .await
    .unwrap();
    assert!(again.reused);

    let proof = verify(&fake, &project, &again).await.unwrap();

    assert_eq!(proof.file_id, again.file_id);
    assert_eq!(proof.local.md5_hex, hex_of(&project.bytes));
}

#[tokio::test]
async fn v2_a_private_link_is_not_public_and_reads_nothing() {
    let fake = FakeGoogle::start();
    let (project, mut share) = shared(&fake, TOTAL).await;
    share.visibility = LinkVisibility::Private(PrivateReason::SharingRestricted);
    let requests_before = fake.requests().len();

    let result = verify(&fake, &project, &share).await;

    assert_eq!(result, Err(VerifyError::NotPublic));
    assert_eq!(fake.requests().len(), requests_before);
    assert_eq!(fake.record_reads(&share.file_id), 0);
}

#[tokio::test]
async fn v3_a_missing_sidecar_is_sidecar_missing() {
    let fake = FakeGoogle::start();
    let (project, share) = shared(&fake, TOTAL).await;
    fs::rename(
        sidecar::path_in(&project.dir),
        project.dir.join("moved-aside.json"),
    )
    .unwrap();

    let result = verify(&fake, &project, &share).await;

    assert_eq!(result, Err(VerifyError::SidecarMissing));
    assert_eq!(fake.record_reads(&share.file_id), 0);
}

#[tokio::test]
async fn v3_an_unreadable_sidecar_is_sidecar_missing() {
    let fake = FakeGoogle::start();
    let (project, share) = shared(&fake, TOTAL).await;
    fs::write(sidecar::path_in(&project.dir), b"{ not json").unwrap();

    let result = verify(&fake, &project, &share).await;

    assert_eq!(result, Err(VerifyError::SidecarMissing));
}

#[tokio::test]
async fn v4_each_sidecar_field_that_differs_is_named() {
    let fake = FakeGoogle::start();
    let (project, share) = shared(&fake, TOTAL).await;
    let original = project.sidecar();
    let edits: Vec<FieldEdit> = vec![
        ("file_id", |s| s.file_id = Some("fake-file-other".into())),
        ("file_id", |s| s.file_id = None),
        ("public", |s| s.public = false),
        ("link", |s| {
            s.web_view_link = Some("https://drive.google.com/file/d/other/view".into());
        }),
        ("link", |s| s.web_view_link = None),
        ("session", |s| {
            s.session_uri = Some("http://127.0.0.1:1/upload/session/9".into());
        }),
        ("last_error", |s| s.last_error = Some("it broke".into())),
        ("offset", |s| s.offset -= 1),
        ("offset", |s| s.offset = 0),
        ("source", |s| s.source = "content/other.mp4".into()),
    ];

    for (field, edit) in edits {
        let mut edited = original.clone();
        edit(&mut edited);
        sidecar::save(&project.dir, &edited).unwrap();
        let result = verify(&fake, &project, &share).await;
        assert_eq!(result, Err(VerifyError::SidecarMismatch(field)), "{field}");
    }
    assert_eq!(fake.record_reads(&share.file_id), 0);

    sidecar::save(&project.dir, &original).unwrap();
    assert!(verify(&fake, &project, &share).await.is_ok());
}

#[tokio::test]
async fn v4_a_sidecar_size_or_time_that_differs_from_the_file_is_local_changed() {
    let fake = FakeGoogle::start();
    let (project, share) = shared(&fake, TOTAL).await;
    let original = project.sidecar();
    let edits: Vec<fn(&mut Sidecar)> = vec![
        |s| {
            s.size += 1;
            s.offset += 1;
        },
        |s| s.size += 1,
        |s| s.modified_ms += 1,
        |s| s.modified_ms -= 1_000,
    ];

    for edit in edits {
        let mut edited = original.clone();
        edit(&mut edited);
        sidecar::save(&project.dir, &edited).unwrap();
        let result = verify(&fake, &project, &share).await;
        assert_eq!(result, Err(VerifyError::LocalChanged), "{edited:?}");
    }
    assert_eq!(fake.record_reads(&share.file_id), 0);
}

#[test]
fn v4_check_sidecar_refuses_an_empty_file_id_and_accepts_a_match() {
    let share = DriveShare {
        file_id: String::new(),
        web_view_link: "https://drive.google.com/file/d/x/view".into(),
        folder_id: "folder".into(),
        visibility: LinkVisibility::Public,
        reused: false,
    };
    let saved = Sidecar {
        version: sidecar::VERSION,
        source: SOURCE.into(),
        size: 10,
        modified_ms: 1_000,
        offset: 10,
        file_id: Some(String::new()),
        web_view_link: Some(share.web_view_link.clone()),
        public: true,
        ..Sidecar::default()
    };
    assert_eq!(
        check_sidecar(&saved, &share, SOURCE, 10, 1_000),
        Err(VerifyError::SidecarMismatch("file_id"))
    );

    let share = DriveShare {
        file_id: "fake-file-1".into(),
        ..share
    };
    let saved = Sidecar {
        file_id: Some("fake-file-1".into()),
        ..saved
    };
    assert_eq!(check_sidecar(&saved, &share, SOURCE, 10, 1_000), Ok(()));
    assert_eq!(
        check_sidecar(&saved, &share, SOURCE, 11, 1_000),
        Err(VerifyError::LocalChanged)
    );
}

#[tokio::test]
async fn v5_a_file_rewritten_after_the_share_is_local_changed() {
    let fake = FakeGoogle::start();
    let (project, share) = shared(&fake, TOTAL).await;
    let modified = project.modified();
    fs::write(&project.file, pattern(TOTAL, 99)).unwrap();
    project.set_modified(modified + Duration::from_secs(5));

    let result = verify(&fake, &project, &share).await;

    assert_eq!(result, Err(VerifyError::LocalChanged));
    assert_eq!(fake.record_reads(&share.file_id), 0);
}

#[tokio::test]
async fn v5_a_rewrite_that_keeps_size_and_time_is_caught_by_the_checksum() {
    let fake = FakeGoogle::start();
    let (project, share) = shared(&fake, TOTAL).await;
    let modified = project.modified();
    fs::write(&project.file, pattern(TOTAL, 99)).unwrap();
    project.set_modified(modified);

    let result = verify(&fake, &project, &share).await;

    assert_eq!(result, Err(VerifyError::ChecksumMismatch));
}

#[tokio::test]
async fn v6_a_missing_local_file_is_local_unreadable() {
    let fake = FakeGoogle::start();
    let (project, share) = shared(&fake, TOTAL).await;
    fs::rename(&project.file, project.dir.join("moved-aside.mp4")).unwrap();

    let result = verify(&fake, &project, &share).await;

    assert!(
        matches!(result, Err(VerifyError::LocalUnreadable(_))),
        "{result:?}"
    );
    assert_eq!(fake.record_reads(&share.file_id), 0);
}

#[tokio::test]
async fn v6_a_folder_in_place_of_the_file_is_local_unreadable() {
    let fake = FakeGoogle::start();
    let (project, share) = shared(&fake, TOTAL).await;
    fs::rename(&project.file, project.dir.join("moved-aside.mp4")).unwrap();
    fs::create_dir(&project.file).unwrap();

    let result = verify(&fake, &project, &share).await;

    assert!(
        matches!(result, Err(VerifyError::LocalUnreadable(_))),
        "{result:?}"
    );
}

#[tokio::test]
async fn v7_a_file_removed_from_drive_is_remote_missing() {
    let fake = FakeGoogle::start();
    let (project, share) = shared(&fake, TOTAL).await;
    fake.remove_file(&share.file_id);

    let result = verify(&fake, &project, &share).await;

    assert_eq!(result, Err(VerifyError::RemoteMissing));
    assert_eq!(fake.record_reads(&share.file_id), 1);
}

#[tokio::test]
async fn v8_a_file_in_the_drive_trash_is_remote_trashed() {
    let fake = FakeGoogle::start();
    let (project, share) = shared(&fake, TOTAL).await;
    fake.trash(&share.file_id);

    let result = verify(&fake, &project, &share).await;

    assert_eq!(result, Err(VerifyError::RemoteTrashed));
}

#[tokio::test]
async fn v9_a_wrong_or_missing_size_is_size_mismatch() {
    let fake = FakeGoogle::start();
    let (project, share) = shared(&fake, TOTAL).await;
    let local = TOTAL as u64;

    fake.misreport(&share.file_id, Misreport::Size(local - 1));
    assert_eq!(
        verify(&fake, &project, &share).await,
        Err(VerifyError::SizeMismatch {
            local,
            remote: Some(local - 1)
        })
    );

    fake.misreport(&share.file_id, Misreport::Size(local + 1));
    assert_eq!(
        verify(&fake, &project, &share).await,
        Err(VerifyError::SizeMismatch {
            local,
            remote: Some(local + 1)
        })
    );

    fake.misreport(&share.file_id, Misreport::NoSize);
    assert_eq!(
        verify(&fake, &project, &share).await,
        Err(VerifyError::SizeMismatch {
            local,
            remote: None
        })
    );
}

#[tokio::test]
async fn v10_a_different_checksum_is_checksum_mismatch() {
    let fake = FakeGoogle::start();
    let (project, share) = shared(&fake, TOTAL).await;
    fake.misreport(
        &share.file_id,
        Misreport::Checksum("00000000000000000000000000000000"),
    );

    let result = verify(&fake, &project, &share).await;

    assert_eq!(result, Err(VerifyError::ChecksumMismatch));
    assert_eq!(fake.record_reads(&share.file_id), 1);
}

#[tokio::test]
async fn v10_the_checksum_is_compared_without_regard_to_case() {
    let fake = FakeGoogle::start();
    let (project, share) = shared(&fake, TOTAL).await;
    let upper: &'static str = hex_of(&project.bytes).to_uppercase().leak();
    fake.misreport(&share.file_id, Misreport::Checksum(upper));

    let proof = verify(&fake, &project, &share).await.unwrap();

    assert_eq!(proof.local.md5_hex, hex_of(&project.bytes));
}

#[tokio::test]
async fn v11_a_checksum_that_never_appears_is_checksum_missing_after_three_reads() {
    let fake = FakeGoogle::start();
    let (project, share) = shared(&fake, TOTAL).await;
    fake.misreport(&share.file_id, Misreport::NoChecksum);

    let result = verify(&fake, &project, &share).await;

    assert_eq!(result, Err(VerifyError::ChecksumMissing));
    assert_eq!(fake.record_reads(&share.file_id), 3);
}

#[tokio::test]
async fn v12_a_checksum_that_appears_on_the_second_read_is_proved() {
    let fake = FakeGoogle::start();
    let (project, share) = shared(&fake, TOTAL).await;
    fake.misreport(&share.file_id, Misreport::NoChecksumFor(1));

    let proof = verify(&fake, &project, &share).await.unwrap();

    assert_eq!(proof.local.md5_hex, hex_of(&project.bytes));
    assert_eq!(fake.record_reads(&share.file_id), 2);
}

#[tokio::test]
async fn v12_a_checksum_later_than_the_attempts_is_checksum_missing() {
    let fake = FakeGoogle::start();
    let (project, share) = shared(&fake, TOTAL).await;
    fake.misreport(&share.file_id, Misreport::NoChecksumFor(3));

    let result = verify(&fake, &project, &share).await;

    assert_eq!(result, Err(VerifyError::ChecksumMissing));
    assert_eq!(fake.record_reads(&share.file_id), 3);
}

#[tokio::test]
async fn v13_an_unreachable_drive_is_offline() {
    let fake = FakeGoogle::start();
    let (project, share) = shared(&fake, TOTAL).await;

    let result = verify_with(
        &closed_port_endpoints(),
        &token(),
        &project,
        &share,
        &AtomicBool::new(false),
    )
    .await;

    assert_eq!(result, Err(VerifyError::Drive(DriveError::Offline)));
}

#[tokio::test]
async fn v14_one_unauthorized_record_read_refreshes_the_token_once() {
    let fake = FakeGoogle::start();
    let (project, share) = shared(&fake, TOTAL).await;
    let tokens = CountingTokens {
        forced: AtomicUsize::new(0),
    };
    fake.push_fault(Fault::Unauthorized);

    let result = verify_with(
        &fake.endpoints(),
        &tokens,
        &project,
        &share,
        &AtomicBool::new(false),
    )
    .await;

    assert!(result.is_ok(), "{result:?}");
    assert_eq!(tokens.forced.load(Ordering::SeqCst), 1);
    assert_eq!(fake.faults_left(), 0);
}

#[tokio::test]
async fn v14_two_unauthorized_record_reads_ask_to_sign_in_again() {
    let fake = FakeGoogle::start();
    let (project, share) = shared(&fake, TOTAL).await;
    let tokens = CountingTokens {
        forced: AtomicUsize::new(0),
    };
    fake.push_fault(Fault::Unauthorized);
    fake.push_fault(Fault::Unauthorized);

    let result = verify_with(
        &fake.endpoints(),
        &tokens,
        &project,
        &share,
        &AtomicBool::new(false),
    )
    .await;

    assert_eq!(result, Err(VerifyError::Drive(DriveError::SignInAgain)));
    assert_eq!(tokens.forced.load(Ordering::SeqCst), 1);
    assert_eq!(fake.faults_left(), 0);
}

#[tokio::test]
async fn v14_a_disabled_drive_api_is_api_disabled() {
    let fake = FakeGoogle::start();
    let (project, share) = shared(&fake, TOTAL).await;
    fake.push_fault(Fault::ApiStatus {
        status: 403,
        reason: "accessNotConfigured",
    });

    let result = verify(&fake, &project, &share).await;

    assert_eq!(result, Err(VerifyError::Drive(DriveError::ApiDisabled)));
}

#[tokio::test]
async fn v14_a_server_error_on_the_record_read_is_a_drive_error() {
    let fake = FakeGoogle::start();
    let (project, share) = shared(&fake, TOTAL).await;
    fake.push_fault(Fault::ApiStatus {
        status: 500,
        reason: "backendError",
    });

    let result = verify(&fake, &project, &share).await;

    assert_eq!(
        result,
        Err(VerifyError::Drive(DriveError::Server {
            status: 500,
            reason: "backendError".into()
        }))
    );
    assert_eq!(fake.record_reads(&share.file_id), 1);
}

#[tokio::test]
async fn v15_cancel_before_the_hash_is_cancelled_with_no_read() {
    let fake = FakeGoogle::start();
    let (project, share) = shared(&fake, 3 * HASH_BUFFER + 1).await;
    let requests_before = fake.requests().len();

    let result = verify_with(
        &fake.endpoints(),
        &token(),
        &project,
        &share,
        &AtomicBool::new(true),
    )
    .await;

    assert_eq!(result, Err(VerifyError::Cancelled));
    assert_eq!(fake.requests().len(), requests_before);
}

#[tokio::test]
async fn v15_cancel_before_a_record_read_is_cancelled_with_no_further_read() {
    let fake = FakeGoogle::start();
    let (project, share) = shared(&fake, TOTAL).await;
    fake.misreport(&share.file_id, Misreport::NoChecksumFor(1));
    let cancel = AtomicBool::new(false);

    let result = verify_with(
        &fake.endpoints(),
        &CancellingTokens { cancel: &cancel },
        &project,
        &share,
        &cancel,
    )
    .await;

    assert_eq!(result, Err(VerifyError::Cancelled));
    assert_eq!(fake.record_reads(&share.file_id), 1);
}

#[test]
fn v15_md5_file_stops_when_cancelled() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("big.mp4");
    fs::write(&path, pattern(3 * HASH_BUFFER + 1, 3)).unwrap();

    assert_eq!(
        md5_file(&path, &AtomicBool::new(true)),
        Err(VerifyError::Cancelled)
    );
}

#[test]
fn v16_md5_file_hashes_the_known_vectors() {
    let dir = tempfile::tempdir().unwrap();
    let empty = dir.path().join("empty.mp4");
    fs::write(&empty, b"").unwrap();
    let abc = dir.path().join("abc.mp4");
    fs::write(&abc, b"abc").unwrap();
    let cancel = AtomicBool::new(false);

    let empty_print = md5_file(&empty, &cancel).unwrap();
    assert_eq!(empty_print.md5_hex, "d41d8cd98f00b204e9800998ecf8427e");
    assert_eq!(empty_print.size, 0);
    let abc_print = md5_file(&abc, &cancel).unwrap();
    assert_eq!(abc_print.md5_hex, "900150983cd24fb0d6963f7d28e17f72");
    assert_eq!(abc_print.size, 3);
}

#[test]
fn v16_md5_file_of_several_buffers_equals_the_one_shot_digest() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("big.mp4");
    let bytes = pattern(3 * HASH_BUFFER + 1, 5);
    fs::write(&path, &bytes).unwrap();

    let print = md5_file(&path, &AtomicBool::new(false)).unwrap();

    assert_eq!(print.md5_hex, hex_of(&bytes));
    assert_eq!(print.size, bytes.len() as u64);
}

#[test]
fn v16_md5_file_of_a_missing_file_is_local_unreadable() {
    let dir = tempfile::tempdir().unwrap();

    let result = md5_file(&dir.path().join("none.mp4"), &AtomicBool::new(false));

    assert!(
        matches!(result, Err(VerifyError::LocalUnreadable(_))),
        "{result:?}"
    );
}

#[test]
fn v19_md5_hex_matches_md5_file() {
    assert_eq!(md5_hex(b"abc"), "900150983cd24fb0d6963f7d28e17f72");
    assert_eq!(md5_hex(b""), "d41d8cd98f00b204e9800998ecf8427e");
}

#[test]
fn default_verify_options_match_the_plan() {
    assert_eq!(
        VerifyOptions::default(),
        VerifyOptions {
            checksum_attempts: 3,
            checksum_wait: Duration::from_secs(2),
        }
    );
}

#[test]
fn verify_upload_future_is_send() {
    fn assert_send<F: Future + Send>(_: F) {}
    let http = DriveHttp::new().unwrap();
    let endpoints = closed_port_endpoints();
    let tokens = token();
    let cancel = AtomicBool::new(false);
    let dir = PathBuf::from("/nonexistent");
    let share = DriveShare {
        file_id: "id".into(),
        web_view_link: "link".into(),
        folder_id: "folder".into(),
        visibility: LinkVisibility::Public,
        reused: false,
    };
    assert_send(verify_upload(
        &http,
        &endpoints,
        &tokens,
        VerifyRequest {
            sidecar_dir: &dir,
            file: &dir,
            share: &share,
            options: verify_options(),
        },
        &cancel,
    ));
}
