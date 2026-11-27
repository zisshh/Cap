use std::sync::atomic::Ordering;

use gpui::{AppContext as _, Bounds, TestAppContext, point, px, size};

use super::*;

#[test]
fn share_uses_the_saved_organization_only_while_it_is_still_yours() {
    let orgs = vec!["first".to_string(), "second".to_string()];
    assert_eq!(
        share_organization(Some("second"), &orgs).as_deref(),
        Some("second")
    );
    assert_eq!(
        share_organization(Some("gone"), &orgs).as_deref(),
        Some("first")
    );
    assert_eq!(share_organization(None, &orgs).as_deref(), Some("first"));
    assert_eq!(share_organization(Some("second"), &[]), None);
}

#[test]
fn the_stack_sits_in_the_bottom_left_corner_of_the_work_area() {
    let area = Bounds {
        origin: point(px(1440.), px(25.)),
        size: size(px(1920.), px(1055.)),
    };
    let one = stack_bounds(area, 1);
    assert_eq!(one.size.width, px(CARD_WIDTH + WINDOW_PADDING * 2.));
    assert_eq!(one.size.height, px(CARD_HEIGHT + WINDOW_PADDING * 2.));
    assert_eq!(one.origin.x, px(1440. + EDGE_OFFSET - WINDOW_PADDING));
    let card_bottom = one.origin.y + one.size.height - px(WINDOW_PADDING);
    assert_eq!(
        card_bottom,
        area.origin.y + area.size.height - px(EDGE_OFFSET)
    );

    let three = stack_bounds(area, 3);
    assert_eq!(
        three.size.height,
        px(3. * CARD_HEIGHT + 2. * CARD_GAP + WINDOW_PADDING * 2.)
    );
    assert_eq!(
        three.origin.y + three.size.height,
        one.origin.y + one.size.height
    );

    let tiny = Bounds {
        origin: point(px(0.), px(0.)),
        size: size(px(800.), px(120.)),
    };
    let squeezed = stack_bounds(tiny, 4);
    assert_eq!(squeezed.size.height, px(120.));
    assert_eq!(squeezed.origin.y, px(0.));
}

#[test]
fn the_card_limit_follows_the_display_height() {
    assert_eq!(max_cards(100.), 1);
    assert_eq!(max_cards(1055.), 6);
    assert_eq!(max_cards(675.), 3);
    assert_eq!(stack_height(0), 0.);
}

#[test]
fn overflow_drops_the_oldest_idle_cards_first() {
    assert!(overflow(&[false, false], 2).is_empty());
    assert_eq!(overflow(&[false, false, false], 2), vec![2]);
    assert_eq!(overflow(&[false, false, true], 2), vec![1]);
    assert_eq!(overflow(&[true, true, true], 1), Vec::<usize>::new());
    assert_eq!(overflow(&[false, true, false, false], 1), vec![3, 2, 0]);
}

#[test]
fn progress_matches_the_tauri_overlay() {
    let rendering =
        |rendered, total| ActionState::Busy(ActionKind::Copy, Stage::Rendering { rendered, total });
    assert_eq!(ActionState::Idle.progress(), 0.);
    assert_eq!(rendering(0, 0).progress(), 0.);
    assert_eq!(rendering(30, 120).progress(), 0.25);
    assert_eq!(rendering(500, 120).progress(), 1.);
    assert_eq!(
        ActionState::Busy(ActionKind::Copy, Stage::Copying).progress(),
        0.5
    );
    assert_eq!(
        ActionState::Busy(ActionKind::Save, Stage::ChoosingLocation).progress(),
        0.
    );
    assert_eq!(
        ActionState::Busy(ActionKind::Share, Stage::Uploading(0.4)).progress(),
        0.4
    );
    assert_eq!(ActionState::Done(ActionKind::Share).progress(), 1.);
    assert_eq!(
        ActionState::Failed(ActionKind::Share, "offline".into()).progress(),
        0.
    );
}

#[test]
fn every_state_has_the_title_its_action_shows() {
    let video = MediaKind::Recording;
    let image = MediaKind::Screenshot;
    let title = |state: ActionState, kind| state.title(kind);
    assert_eq!(title(ActionState::Idle, video), None);
    assert_eq!(
        title(
            ActionState::Busy(
                ActionKind::Share,
                Stage::Rendering {
                    rendered: 1,
                    total: 2
                }
            ),
            video
        ),
        Some("Rendering video")
    );
    assert_eq!(
        title(
            ActionState::Busy(ActionKind::Share, Stage::Uploading(0.)),
            video
        ),
        Some("Creating shareable link")
    );
    assert_eq!(
        title(ActionState::Done(ActionKind::Share), video),
        Some("Shareable link copied")
    );
    assert_eq!(
        title(ActionState::Done(ActionKind::Copy), image),
        Some("Copied to clipboard")
    );
    assert_eq!(
        title(
            ActionState::Busy(ActionKind::Save, Stage::ChoosingLocation),
            video
        ),
        Some("Preparing")
    );
    assert_eq!(
        title(ActionState::Busy(ActionKind::Save, Stage::Saving), image),
        Some("Saving image")
    );
    assert_eq!(
        title(ActionState::Done(ActionKind::Save), video),
        Some("Video saved")
    );
    assert_eq!(
        title(ActionState::Failed(ActionKind::Share, "x".into()), video),
        Some("Couldn't create the link")
    );

    assert_eq!(
        ActionState::Busy(ActionKind::Save, Stage::ChoosingLocation)
            .message(image)
            .as_deref(),
        Some("Choose where to save the image")
    );
    assert_eq!(
        ActionState::Busy(ActionKind::Share, Stage::Uploading(0.427))
            .message(video)
            .as_deref(),
        Some("42%")
    );
    assert_eq!(
        ActionState::Failed(ActionKind::Share, "Upload failed".into())
            .message(video)
            .as_deref(),
        Some("Upload failed")
    );
}

#[test]
fn failed_cards_show_a_hint_instead_of_the_raw_error() {
    let raw = "create_or_get_video/error/500 Internal Server Error".to_string();
    assert_eq!(
        failure_message(ActionKind::Share, raw.clone()),
        "Check your connection and try again."
    );
    assert_eq!(
        failure_message(ActionKind::Copy, raw.clone()),
        "Something went wrong. Try again."
    );
    assert_eq!(
        failure_message(ActionKind::Save, raw),
        "Something went wrong. Try again."
    );

    for written in [
        tr::editor::export::sign_in_required().to_string(),
        tr::editor::export::upgrade_message().to_string(),
        "Export stopped to protect your computer: memory pressure stayed critically high."
            .to_string(),
    ] {
        assert_eq!(failure_message(ActionKind::Share, written.clone()), written);
    }
}

#[test]
fn details_read_like_the_tauri_strip() {
    assert_eq!(format_duration(0.4), "0:00");
    assert_eq!(format_duration(65.2), "1:05");
    assert_eq!(format_duration(3725.), "1:02:05");
    assert_eq!(format_size(3 * 1024 * 1024 + 512 * 1024), "3.50 MB");
}

fn bundle(dir: &tempfile::TempDir, name: &str) -> PathBuf {
    let path = dir.path().join(format!("{name}.cap"));
    std::fs::create_dir_all(&path).unwrap();
    path
}

fn paths(overlay: &Entity<Overlay>, cx: &mut TestAppContext) -> Vec<PathBuf> {
    overlay.read_with(cx, |overlay, _| {
        overlay
            .entries
            .iter()
            .map(|entry| entry.path.clone())
            .collect()
    })
}

#[gpui::test]
fn recordings_stack_newest_first_and_never_twice(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let first = bundle(&dir, "first");
    let second = bundle(&dir, "second");
    let overlay = cx.new(|_| Overlay::default());
    overlay.update(cx, |overlay, cx| {
        overlay.add(first.clone(), MediaKind::Recording, cx);
        overlay.add(second.clone(), MediaKind::Recording, cx);
        overlay.add(first.clone(), MediaKind::Recording, cx);
    });
    assert_eq!(paths(&overlay, cx), vec![second, first]);
}

#[gpui::test]
fn a_thumbnail_written_after_the_card_appears_fills_it_in(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let recording = bundle(&dir, "recording");
    let overlay = cx.new(|_| Overlay::default());
    overlay.update(cx, |overlay, cx| {
        overlay.add(recording.clone(), MediaKind::Recording, cx)
    });
    let thumbnail = |cx: &mut TestAppContext| {
        overlay.read_with(cx, |overlay, _| overlay.entries[0].thumbnail.clone())
    };
    assert_eq!(thumbnail(cx), None);

    let written = crate::library::bundle_thumbnail_path(&recording);
    std::fs::create_dir_all(written.parent().unwrap()).unwrap();
    std::fs::write(&written, b"jpeg").unwrap();
    overlay.update(cx, |overlay, cx| overlay.fill_thumbnails(cx));
    assert_eq!(thumbnail(cx), Some(written));
}

#[gpui::test]
fn a_screenshot_joins_only_a_stack_that_is_already_up(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let screenshot = dir.path().join("shot.cap").join("shot.png");
    std::fs::create_dir_all(screenshot.parent().unwrap()).unwrap();
    std::fs::write(&screenshot, b"png").unwrap();
    let recording = bundle(&dir, "recording");
    let overlay = cx.new(|_| Overlay::default());

    overlay.update(cx, |overlay, cx| {
        overlay.set_hidden(Capture::Screenshot, true, cx);
        overlay.screenshot_captured(Some(&screenshot), cx);
    });
    assert!(paths(&overlay, cx).is_empty());
    assert!(overlay.read_with(cx, |overlay, _| !overlay.hidden()));

    overlay.update(cx, |overlay, cx| {
        overlay.add(recording.clone(), MediaKind::Recording, cx);
        overlay.set_hidden(Capture::Screenshot, true, cx);
        overlay.screenshot_captured(Some(&screenshot), cx);
    });
    assert_eq!(paths(&overlay, cx), vec![screenshot.clone(), recording]);
    let kind = overlay.read_with(cx, |overlay, _| overlay.entries[0].kind);
    assert_eq!(kind, MediaKind::Screenshot);

    overlay.update(cx, |overlay, cx| {
        overlay.set_hidden(Capture::Screenshot, true, cx);
        overlay.screenshot_captured(None, cx);
    });
    assert_eq!(paths(&overlay, cx).len(), 2);
    assert!(overlay.read_with(cx, |overlay, _| !overlay.hidden()));
}

#[gpui::test]
fn coming_back_from_a_capture_drops_recordings_deleted_meanwhile(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let kept = bundle(&dir, "kept");
    let deleted = bundle(&dir, "deleted");
    let busy = bundle(&dir, "busy");
    let overlay = cx.new(|_| Overlay::default());
    overlay.update(cx, |overlay, cx| {
        overlay.add(kept.clone(), MediaKind::Recording, cx);
        overlay.add(deleted.clone(), MediaKind::Recording, cx);
        overlay.add(busy.clone(), MediaKind::Recording, cx);
        let id = overlay.entries[0].id;
        assert!(overlay.begin(id, ActionKind::Share, Stage::Uploading(0.), cx));
        overlay.set_hidden(Capture::Screenshot, true, cx);
    });
    std::fs::remove_dir_all(&deleted).unwrap();
    std::fs::remove_dir_all(&busy).unwrap();
    overlay.update(cx, |overlay, cx| {
        overlay.set_hidden(Capture::Screenshot, false, cx)
    });
    assert_eq!(paths(&overlay, cx), vec![busy, kept]);
}

#[gpui::test]
fn one_action_at_a_time_and_closing_cancels_it(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let path = bundle(&dir, "recording");
    let overlay = cx.new(|_| Overlay::default());
    let (id, cancel) = overlay.update(cx, |overlay, cx| {
        overlay.add(path.clone(), MediaKind::Recording, cx);
        let id = overlay.entries[0].id;
        assert!(overlay.begin(
            id,
            ActionKind::Share,
            Stage::Rendering {
                rendered: 0,
                total: 0
            },
            cx
        ));
        assert!(!overlay.begin(id, ActionKind::Copy, Stage::Copying, cx));
        (id, overlay.cancel_flag(id))
    });
    assert!(!cancel.load(Ordering::Acquire));
    overlay.update(cx, |overlay, cx| overlay.remove(id, cx));
    assert!(cancel.load(Ordering::Acquire));
    assert!(paths(&overlay, cx).is_empty());
}

#[gpui::test]
fn an_action_on_a_deleted_recording_closes_its_card(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let path = bundle(&dir, "recording");
    let overlay = cx.new(|_| Overlay::default());
    let id = overlay.update(cx, |overlay, cx| {
        overlay.add(path.clone(), MediaKind::Recording, cx);
        overlay.entries[0].id
    });
    std::fs::remove_dir_all(&path).unwrap();
    let started = overlay.update(cx, |overlay, cx| {
        overlay.begin(id, ActionKind::Copy, Stage::Copying, cx)
    });
    assert!(!started);
    assert!(paths(&overlay, cx).is_empty());
}

#[gpui::test]
fn finished_and_failed_actions_settle_back_to_the_actions(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let path = bundle(&dir, "recording");
    let overlay = cx.new(|_| Overlay::default());
    let id = overlay.update(cx, |overlay, cx| {
        overlay.add(path.clone(), MediaKind::Recording, cx);
        let id = overlay.entries[0].id;
        overlay.set_state(id, ActionState::Done(ActionKind::Copy), cx);
        id
    });
    let state = |cx: &mut TestAppContext| {
        overlay.read_with(cx, |overlay, _| overlay.entry(id).unwrap().state.clone())
    };
    cx.executor().advance_clock(DONE_VISIBLE / 2);
    assert_eq!(state(cx), ActionState::Done(ActionKind::Copy));
    cx.executor().advance_clock(DONE_VISIBLE);
    assert_eq!(state(cx), ActionState::Idle);

    overlay.update(cx, |overlay, cx| {
        overlay.set_state(
            id,
            ActionState::Failed(ActionKind::Share, "Upload failed".into()),
            cx,
        )
    });
    cx.executor().advance_clock(DONE_VISIBLE);
    assert!(matches!(state(cx), ActionState::Failed(..)));
    cx.executor().advance_clock(FAILURE_VISIBLE);
    assert_eq!(state(cx), ActionState::Idle);
}

#[gpui::test]
fn the_card_limit_keeps_a_busy_card_over_an_idle_newer_one(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let oldest = bundle(&dir, "oldest");
    let middle = bundle(&dir, "middle");
    let newest = bundle(&dir, "newest");
    let overlay = cx.new(|_| Overlay::default());
    overlay.update(cx, |overlay, cx| {
        overlay.add(oldest.clone(), MediaKind::Recording, cx);
        let id = overlay.entries[0].id;
        assert!(overlay.begin(id, ActionKind::Share, Stage::Uploading(0.5), cx));
        overlay.add(middle.clone(), MediaKind::Recording, cx);
        overlay.set_card_limit(2, cx);
        overlay.add(newest.clone(), MediaKind::Recording, cx);
    });
    assert_eq!(paths(&overlay, cx), vec![newest, oldest]);
}

#[gpui::test]
fn a_screenshot_during_a_recording_keeps_the_stack_hidden(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let recording = bundle(&dir, "recording");
    let screenshot = dir.path().join("shot.cap").join("shot.png");
    std::fs::create_dir_all(screenshot.parent().unwrap()).unwrap();
    std::fs::write(&screenshot, b"png").unwrap();
    let overlay = cx.new(|_| Overlay::default());
    overlay.update(cx, |overlay, cx| {
        overlay.add(recording.clone(), MediaKind::Recording, cx);
        overlay.set_hidden(Capture::Recording, true, cx);
        overlay.set_hidden(Capture::Screenshot, true, cx);
        overlay.screenshot_captured(Some(&screenshot), cx);
    });
    assert!(overlay.read_with(cx, |overlay, _| overlay.hidden()));
    assert_eq!(paths(&overlay, cx), vec![screenshot, recording]);
    overlay.update(cx, |overlay, cx| {
        overlay.set_hidden(Capture::Screenshot, true, cx);
        overlay.screenshot_captured(None, cx);
    });
    assert!(overlay.read_with(cx, |overlay, _| overlay.hidden()));
    overlay.update(cx, |overlay, cx| {
        overlay.set_hidden(Capture::Recording, false, cx)
    });
    assert!(overlay.read_with(cx, |overlay, _| !overlay.hidden()));
}

#[gpui::test]
fn a_chosen_export_path_only_starts_the_card_still_waiting_for_it(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let path = bundle(&dir, "screenshot");
    let overlay = cx.new(|_| Overlay::default());
    let id = overlay.update(cx, |overlay, cx| {
        overlay.add(path.clone(), MediaKind::Screenshot, cx);
        overlay.entries[0].id
    });
    let state = |cx: &mut TestAppContext| {
        overlay.read_with(cx, |overlay, _| overlay.entry(id).unwrap().state.clone())
    };
    let destination = dir.path().join("out.png");

    overlay.update(cx, |overlay, cx| {
        overlay.save_to(id, destination.clone(), cx)
    });
    assert_eq!(state(cx), ActionState::Idle);

    overlay.update(cx, |overlay, cx| {
        assert!(overlay.begin(id, ActionKind::Save, Stage::ChoosingLocation, cx));
        overlay.save_to(id, destination.clone(), cx);
    });
    assert!(
        matches!(state(cx), ActionState::Busy(ActionKind::Save, stage) if stage != Stage::ChoosingLocation)
    );

    overlay.update(cx, |overlay, cx| overlay.remove(id, cx));
    overlay.update(cx, |overlay, cx| overlay.save_to(id, destination, cx));
    assert!(paths(&overlay, cx).is_empty());
}

#[gpui::test]
fn a_failed_export_dialog_fails_only_the_card_waiting_for_it(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let path = bundle(&dir, "recording");
    let overlay = cx.new(|_| Overlay::default());
    let id = overlay.update(cx, |overlay, cx| {
        overlay.add(path.clone(), MediaKind::Recording, cx);
        overlay.entries[0].id
    });
    let state = |cx: &mut TestAppContext| {
        overlay.read_with(cx, |overlay, _| overlay.entry(id).unwrap().state.clone())
    };

    overlay.update(cx, |overlay, cx| {
        overlay.dialog_failed(id, "File dialog unavailable".into(), cx)
    });
    assert_eq!(state(cx), ActionState::Idle);

    overlay.update(cx, |overlay, cx| {
        assert!(overlay.begin(id, ActionKind::Save, Stage::ChoosingLocation, cx));
        overlay.dialog_failed(id, "File dialog unavailable".into(), cx);
    });
    assert_eq!(
        state(cx),
        ActionState::Failed(ActionKind::Save, "File dialog unavailable".into())
    );
    assert_eq!(
        state(cx).message(MediaKind::Recording).as_deref(),
        Some("File dialog unavailable")
    );
}

fn sharing(id: &str, link: &str) -> SharingMeta {
    SharingMeta {
        id: id.into(),
        link: link.into(),
        content_hash: None,
    }
}

#[test]
fn screenshots_always_share_through_cap() {
    let provider = share_provider_for(MediaKind::Screenshot, ShareProvider::GoogleDrive);
    assert_eq!(provider, ShareProvider::Cap);
    assert_eq!(
        share_provider_for(MediaKind::Recording, ShareProvider::GoogleDrive),
        ShareProvider::GoogleDrive
    );
    assert_eq!(
        share_provider_for(MediaKind::Recording, ShareProvider::Cap),
        ShareProvider::Cap
    );

    let cap = sharing("shot", "https://cap.so/s/shot");
    assert_eq!(
        reusable_link(Some(&cap), provider).as_deref(),
        Some("https://cap.so/s/shot")
    );
    assert_eq!(
        share_plan(
            MediaKind::Screenshot,
            link_route(provider, true, false),
            false,
            None
        ),
        SharePlan::SignIn
    );
    assert_eq!(
        share_plan(
            MediaKind::Screenshot,
            link_route(provider, true, true),
            true,
            None
        ),
        SharePlan::Cap
    );
}

#[test]
fn only_the_chosen_providers_link_is_reused() {
    let drive = sharing(
        "gdrive:f1",
        "https://drive.google.com/file/d/f1/view?usp=drivesdk",
    );
    let cap = sharing("video", "https://cap.so/s/video");
    assert_eq!(
        reusable_link(Some(&drive), ShareProvider::GoogleDrive).as_deref(),
        Some("https://drive.google.com/file/d/f1/view?usp=drivesdk")
    );
    assert_eq!(reusable_link(Some(&drive), ShareProvider::Cap), None);
    assert_eq!(reusable_link(Some(&cap), ShareProvider::GoogleDrive), None);
    assert_eq!(
        reusable_link(Some(&cap), ShareProvider::Cap).as_deref(),
        Some("https://cap.so/s/video")
    );
    assert_eq!(reusable_link(None, ShareProvider::GoogleDrive), None);
}

#[test]
fn a_long_recording_shares_to_drive_signed_out_without_a_cap_plan() {
    let provider = share_provider_for(MediaKind::Recording, ShareProvider::GoogleDrive);
    let route = link_route(provider, true, false);
    assert_eq!(
        share_plan(MediaKind::Recording, route, false, Some(301.)),
        SharePlan::Drive
    );
    assert_eq!(
        share_plan(
            MediaKind::Recording,
            link_route(provider, false, true),
            true,
            Some(10.)
        ),
        SharePlan::ConnectDrive
    );
}

#[test]
fn the_cap_route_keeps_its_plan_checks() {
    let cap = LinkRoute::Cap;
    assert_eq!(
        share_plan(MediaKind::Recording, cap, false, Some(301.)),
        SharePlan::Upgrade
    );
    assert_eq!(
        share_plan(MediaKind::Recording, cap, false, Some(299.)),
        SharePlan::Cap
    );
    assert_eq!(
        share_plan(MediaKind::Recording, cap, true, Some(301.)),
        SharePlan::Cap
    );
    assert_eq!(
        share_plan(MediaKind::Screenshot, cap, false, None),
        SharePlan::Upgrade
    );
    assert_eq!(
        share_plan(MediaKind::Recording, LinkRoute::SignInToCap, true, None),
        SharePlan::SignIn
    );
}

#[test]
fn drive_failures_keep_their_written_message() {
    for error in [
        DriveError::Offline,
        DriveError::StorageFull,
        DriveError::ApiDisabled,
        DriveError::Server {
            status: 500,
            reason: "backendError".into(),
        },
    ] {
        let message = crate::gdrive::upload_error_message(&error);
        assert_eq!(failure_message(ActionKind::Share, message.clone()), message);
    }
    let connect = tr::gdrive::connect_to_share().to_string();
    assert_eq!(failure_message(ActionKind::Share, connect.clone()), connect);
    let missing = tr::gdrive::error_missing_file().to_string();
    assert_eq!(failure_message(ActionKind::Share, missing.clone()), missing);
}

fn drive_share(visibility: crate::gdrive::LinkVisibility) -> crate::gdrive::DriveShare {
    crate::gdrive::DriveShare {
        file_id: "f1".into(),
        web_view_link: "https://drive.google.com/file/d/f1/view?usp=drivesdk".into(),
        folder_id: "folder".into(),
        visibility,
        reused: false,
    }
}

#[test]
fn a_private_drive_link_is_copied_with_its_note_on_the_card() {
    use crate::gdrive::{LinkVisibility, PrivateReason, ShareFailure, private_link_message};

    let link = "https://drive.google.com/file/d/f1/view?usp=drivesdk".to_string();
    assert_eq!(
        drive_outcome(Ok(drive_share(LinkVisibility::Public))),
        Ok(ShareOutcome::Link(link.clone(), None))
    );
    let note = private_link_message(&PrivateReason::SharingRestricted);
    assert_eq!(
        drive_outcome(Ok(drive_share(LinkVisibility::Private(
            PrivateReason::SharingRestricted
        )))),
        Ok(ShareOutcome::Link(link, Some(note.clone())))
    );
    assert_eq!(
        drive_outcome(Err(ShareFailure::Drive(DriveError::NotConfigured))),
        Ok(ShareOutcome::ConnectDrive)
    );
    assert_eq!(
        drive_outcome(Err(ShareFailure::Drive(DriveError::NotConnected))),
        Ok(ShareOutcome::ConnectDrive)
    );
    assert_eq!(
        drive_outcome(Err(ShareFailure::Drive(DriveError::Offline))),
        Err(crate::gdrive::upload_error_message(&DriveError::Offline))
    );

    let done = ActionState::Done(ActionKind::Share);
    assert_eq!(
        card_message(&done, MediaKind::Recording, Some(&note)),
        Some(note.clone())
    );
    assert_eq!(
        card_message(&done, MediaKind::Recording, None),
        done.message(MediaKind::Recording)
    );
    let busy = ActionState::Busy(ActionKind::Share, Stage::Uploading(0.5));
    assert_eq!(
        card_message(&busy, MediaKind::Recording, Some(&note)),
        busy.message(MediaKind::Recording)
    );
    assert_eq!(card_visible(&done, Some(&note)), Some(FAILURE_VISIBLE));
    assert_eq!(card_visible(&done, None), Some(DONE_VISIBLE));
}

#[test]
fn a_second_drive_share_says_it_is_already_uploading() {
    use crate::gdrive::ShareFailure;

    let message = tr::gdrive::already_uploading().to_string();
    assert_eq!(
        drive_outcome(Err(ShareFailure::AlreadyUploading)),
        Err(message.clone())
    );
    assert_eq!(failure_message(ActionKind::Share, message.clone()), message);
}

#[test]
fn the_share_button_reads_save_to_drive_on_the_drive_route() {
    use crate::gdrive::ShareProvider::{Cap, GoogleDrive};
    use MediaKind::{Recording, Screenshot};

    let save = tr::gdrive::save_to_drive();
    let create = tr::recordings_overlay::create_link();
    let copy = tr::recordings_overlay::copy_link();
    assert_eq!(share_label(Recording, GoogleDrive, false, false), save);
    assert_eq!(share_label(Recording, GoogleDrive, false, true), save);
    assert_eq!(share_label(Recording, GoogleDrive, true, true), save);
    assert_eq!(share_label(Recording, GoogleDrive, true, false), copy);
    assert_eq!(share_label(Recording, Cap, false, false), create);
    assert_eq!(share_label(Recording, Cap, false, true), create);
    assert_eq!(share_label(Recording, Cap, true, true), copy);
    assert_eq!(share_label(Screenshot, GoogleDrive, false, true), create);
    assert_eq!(share_label(Screenshot, GoogleDrive, true, true), copy);
}

#[test]
fn drive_share_titles_say_google_drive_and_cap_keeps_its_titles() {
    use crate::gdrive::ShareProvider::{Cap, GoogleDrive};
    use MediaKind::{Recording, Screenshot};

    let uploading = ActionState::Busy(ActionKind::Share, Stage::Uploading(0.5));
    let rendering = ActionState::Busy(
        ActionKind::Share,
        Stage::Rendering {
            rendered: 1,
            total: 2,
        },
    );
    let done = ActionState::Done(ActionKind::Share);
    let copied = ActionState::Done(ActionKind::Copy);
    assert_eq!(
        uploading.title_for(Recording, GoogleDrive),
        Some(tr::gdrive::saving_to_drive())
    );
    assert_eq!(
        done.title_for(Recording, GoogleDrive),
        Some(tr::gdrive::saved_link_copied())
    );
    assert_eq!(
        rendering.title_for(Recording, GoogleDrive),
        rendering.title(Recording)
    );
    assert_eq!(
        copied.title_for(Recording, GoogleDrive),
        copied.title(Recording)
    );
    assert_eq!(ActionState::Idle.title_for(Recording, GoogleDrive), None);
    for state in [&uploading, &rendering, &done, &copied] {
        assert_eq!(state.title_for(Recording, Cap), state.title(Recording));
        assert_eq!(
            state.title_for(Screenshot, GoogleDrive),
            state.title(Screenshot)
        );
    }
}

#[test]
fn the_setting_skips_reusing_a_drive_link_so_the_check_sees_the_upload() {
    use crate::gdrive::ShareProvider::{Cap, GoogleDrive};

    assert!(reuse_existing_link(Cap, false));
    assert!(reuse_existing_link(Cap, true));
    assert!(reuse_existing_link(GoogleDrive, false));
    assert!(!reuse_existing_link(GoogleDrive, true));
}

#[test]
fn a_cleanup_result_becomes_the_card_note() {
    use crate::gdrive::cleanup::{Cleanup, Kept};

    assert_eq!(
        cleanup_card(&Cleanup::Trashed),
        CardCleanup {
            note: Some(tr::gdrive::trashed_card().to_string()),
            remove: true,
        }
    );
    let nothing = CardCleanup {
        note: None,
        remove: false,
    };
    assert_eq!(cleanup_card(&Cleanup::Gone), nothing);
    assert_eq!(cleanup_card(&Cleanup::Off), nothing);
    assert_eq!(cleanup_card(&Cleanup::Kept(Kept::Cancelled)), nothing);
    assert_eq!(
        cleanup_card(&Cleanup::Kept(Kept::InUse)),
        CardCleanup {
            note: Some(tr::gdrive::kept_in_use().to_string()),
            remove: false,
        }
    );
    let trashed = tr::gdrive::trashed_card();
    assert_eq!(
        card_visible(&ActionState::Done(ActionKind::Share), Some(trashed)),
        Some(FAILURE_VISIBLE)
    );
}

#[gpui::test]
fn a_trashed_card_goes_when_its_time_ends_and_a_gone_one_stays(cx: &mut TestAppContext) {
    use crate::gdrive::cleanup::Cleanup;

    let dir = tempfile::tempdir().unwrap();
    let trashed = bundle(&dir, "trashed");
    let gone = bundle(&dir, "gone");
    let overlay = cx.new(|_| Overlay::default());
    let (trashed_id, gone_id) = overlay.update(cx, |overlay, cx| {
        overlay.add(trashed.clone(), MediaKind::Recording, cx);
        let trashed_id = overlay.entries[0].id;
        overlay.add(gone.clone(), MediaKind::Recording, cx);
        let gone_id = overlay.entries[0].id;
        overlay.apply_cleanup(trashed_id, &Cleanup::Trashed);
        overlay.apply_cleanup(gone_id, &Cleanup::Gone);
        overlay.set_state(trashed_id, ActionState::Done(ActionKind::Share), cx);
        overlay.set_state(gone_id, ActionState::Done(ActionKind::Share), cx);
        (trashed_id, gone_id)
    });
    overlay.read_with(cx, |overlay, _| {
        assert_eq!(
            overlay.entry(trashed_id).unwrap().share_note.as_deref(),
            Some(tr::gdrive::trashed_card())
        );
        assert_eq!(overlay.entry(gone_id).unwrap().share_note, None);
    });
    cx.executor().advance_clock(DONE_VISIBLE + DONE_VISIBLE / 2);
    assert_eq!(paths(&overlay, cx), vec![gone.clone(), trashed.clone()]);
    cx.executor().advance_clock(FAILURE_VISIBLE);
    assert_eq!(paths(&overlay, cx), vec![gone]);
    overlay.read_with(cx, |overlay, _| {
        assert_eq!(overlay.entry(gone_id).unwrap().state, ActionState::Idle);
    });
}

#[test]
fn only_a_move_refreshes_the_library_lists() {
    use crate::gdrive::cleanup::{Cleanup, Kept};

    assert!(library_changed(&Cleanup::Trashed));
    for result in [
        Cleanup::Off,
        Cleanup::Gone,
        Cleanup::Kept(Kept::EditedAfterSave),
        Cleanup::Kept(Kept::Cancelled),
    ] {
        assert!(!library_changed(&result), "{result:?}");
    }
}

#[test]
fn a_card_being_checked_says_so_instead_of_a_finished_upload() {
    use crate::gdrive::ShareProvider::{Cap, GoogleDrive};

    let checking = ActionState::Busy(ActionKind::Share, Stage::Checking);
    assert_eq!(
        checking.title_for(MediaKind::Recording, GoogleDrive),
        Some(tr::gdrive::checking())
    );
    assert_eq!(checking.message(MediaKind::Recording), None);
    let uploaded = ActionState::Busy(ActionKind::Share, Stage::Uploading(1.));
    assert_eq!(
        uploaded.title_for(MediaKind::Recording, GoogleDrive),
        Some(tr::gdrive::saving_to_drive())
    );
    assert_eq!(
        uploaded.title_for(MediaKind::Recording, Cap),
        Some(tr::recordings_overlay::progress::creating_link())
    );
    assert_eq!(
        uploaded.message(MediaKind::Recording).as_deref(),
        Some("100%")
    );
}

#[test]
fn a_kept_note_never_replaces_the_private_link_note() {
    use crate::gdrive::cleanup::{Cleanup, Kept, kept_message};

    let private = Some(tr::gdrive::private_link().to_string());
    for kept in [Kept::Private, Kept::InUse, Kept::Cancelled] {
        assert_eq!(
            card_note(private.clone(), &Cleanup::Kept(kept.clone())),
            private,
            "{kept:?}"
        );
        assert_eq!(
            card_note(None, &Cleanup::Kept(kept.clone())),
            kept_message(&kept)
        );
    }
    assert_eq!(
        card_note(private.clone(), &Cleanup::Trashed).as_deref(),
        Some(tr::gdrive::trashed_card())
    );
    assert_eq!(card_note(private.clone(), &Cleanup::Gone), private);
    assert_eq!(card_note(None, &Cleanup::Off), None);
}

#[test]
fn only_a_drive_save_asks_for_the_move_and_it_carries_the_cards_cancel_flag() {
    use crate::gdrive::LinkVisibility::Public;

    let file = PathBuf::from("/recordings/a.cap/output/result.mp4");
    let failed: Result<crate::gdrive::DriveShare, String> = Err("offline".into());
    assert!(saved_to_drive(&failed, file.clone()).is_none());
    let saved = || saved_to_drive(&Ok::<_, String>(drive_share(Public)), file.clone());
    assert!(saved().is_some());

    let cancel = Arc::new(AtomicBool::new(false));
    let project = PathBuf::from("/recordings/a.cap");
    assert!(drive_cleanup_request(project.clone(), None, || true, &cancel).is_none());
    let mut asked = false;
    assert!(
        drive_cleanup_request(
            project.clone(),
            None,
            || {
                asked = true;
                true
            },
            &cancel
        )
        .is_none()
    );
    assert!(!asked, "a Cap share must not even read the setting");
    assert!(drive_cleanup_request(project.clone(), saved(), || false, &cancel).is_none());

    let request = drive_cleanup_request(project.clone(), saved(), || true, &cancel).unwrap();
    assert_eq!(request.project_dir, project);
    assert_eq!(request.file, file);
    assert_eq!(request.share, drive_share(Public));
    assert!(request.editor.is_none());
    assert!(Arc::ptr_eq(&request.cancel, &cancel));
}

#[test]
fn the_share_task_moves_only_through_the_drive_request_with_the_cards_flag() {
    let source = include_str!("../recordings_overlay.rs");
    let start = source.find("    fn share(&mut self").unwrap();
    let body = &source[start..];
    let body = &body[..body.find("\n    }\n").unwrap()];
    assert!(body.contains("let cancel = self.cancel_flag(id);"));
    let packed: String = body.chars().filter(|c| !c.is_whitespace()).collect();
    assert!(
        packed
            .contains("drive_cleanup_request(project_dir,saved,cleanup::trash_after_save,&cancel")
    );
    assert_eq!(body.matches("cleanup::trash_saved(").count(), 1);
    assert!(body.contains("if library_changed(&outcome)"));
    let order = [
        "Ok(ShareOutcome::Link(link, note))",
        "drive_cleanup_request(",
        "Stage::Checking",
        "cleanup::trash_saved(request, &cleanup::CleanupEnv::live())",
        "overlay.apply_cleanup(id, &outcome)",
        "finish(&this, id, ActionKind::Share, result, &cancel, cx)",
    ];
    let at: Vec<usize> = order
        .iter()
        .map(|step| {
            body.find(step)
                .unwrap_or_else(|| panic!("share must contain {step}"))
        })
        .collect();
    assert!(
        at.windows(2).all(|pair| pair[0] < pair[1]),
        "the move uses the request built from the saved link, before the card finishes: {at:?}"
    );
}

#[test]
fn a_render_saved_from_the_card_into_its_own_folder_is_a_copy_inside() {
    use crate::gdrive::LinkVisibility::Public;
    use crate::gdrive::cleanup::{self, Kept};

    let arm = |project: &Path| {
        cleanup::arm(
            project,
            drive_share(Public),
            project.join("output/result.mp4"),
            cleanup::edit_fingerprint(project).unwrap(),
        )
    };
    let dir = tempfile::tempdir().unwrap();
    let project = bundle(&dir, "saved");
    let outside = dir.path().join("copy.mp4");
    for (kind, saved_to, result) in [
        (MediaKind::Recording, outside.clone(), Ok(())),
        (
            MediaKind::Recording,
            project.join("copy.mp4"),
            Err("render failed".to_string()),
        ),
        (MediaKind::Screenshot, project.join("copy.png"), Ok(())),
    ] {
        cleanup::forget_session(&project);
        record_saved_copy(kind, &project, &saved_to, &result);
        assert_eq!(arm(&project), Ok(()), "{}", saved_to.display());
    }

    cleanup::forget_session(&project);
    record_saved_copy(
        MediaKind::Recording,
        &project,
        &project.join("copy.mp4"),
        &Ok(()),
    );
    assert_eq!(arm(&project), Err(Kept::CopySavedInside));
    cleanup::forget_session(&project);
}

#[test]
fn the_cards_save_records_its_copy_after_the_render_and_before_it_finishes() {
    let source = include_str!("../recordings_overlay.rs");
    let start = source.find("    fn save_to(&mut self").unwrap();
    let body = &source[start..];
    let body = &body[..body.find("\n    }\n").unwrap()];
    let render = body.find("render_for_project(").expect("render");
    let record = body
        .find("record_saved_copy(kind, &project, &saved_to, &result)")
        .expect("the card's save must record where its copy went");
    let finish = body
        .find("finish(&this, id, ActionKind::Save, result")
        .expect("finish");
    assert!(render < record && record < finish);
}

#[gpui::test]
fn a_trashed_card_offers_nothing_and_cannot_start_again(cx: &mut TestAppContext) {
    use crate::gdrive::cleanup::Cleanup;

    let dir = tempfile::tempdir().unwrap();
    let path = bundle(&dir, "moved");
    let overlay = cx.new(|_| Overlay::default());
    let id = overlay.update(cx, |overlay, cx| {
        overlay.add(path.clone(), MediaKind::Recording, cx);
        let id = overlay.entries[0].id;
        overlay.apply_cleanup(id, &Cleanup::Trashed);
        overlay.set_state(id, ActionState::Done(ActionKind::Share), cx);
        id
    });
    assert!(path.exists());
    let started = overlay.update(cx, |overlay, cx| {
        overlay.begin(id, ActionKind::Share, Stage::Uploading(0.), cx)
    });
    assert!(!started);
    assert!(paths(&overlay, cx).is_empty());
}
