//! Adversarial coordinator checks: synthetic events, temporary settings/database,
//! no microphone, model inference, external requests or personal data.
use super::*;
use crate::settings::Settings;
use phorminx_persistence::RetentionPolicy;

struct Fixture {
    host: Host,
    directory: tempfile::TempDir,
    id: i64,
}

fn fixture() -> Fixture {
    let directory = tempfile::tempdir().unwrap();
    let store = SettingsStore::new(directory.path().join("settings.toml")).unwrap();
    let mut settings = Settings::default();
    settings.privacy.history_retention = HistoryRetention::Indefinite;
    store.save(&settings).unwrap();
    let mut host = Host::new(store).unwrap();
    host.db
        .history()
        .set_retention(RetentionPolicy::Indefinite, now_ms())
        .unwrap();
    let id = host
        .db
        .meetings()
        .create("Synthetic meeting", "system", now_ms())
        .unwrap()
        .unwrap();
    host.view.session_id = Some(id);
    host.config.provider.model = "synthetic-chat".into();
    host.config.preset = "Help with this meeting.".into();
    Fixture {
        host,
        directory,
        id,
    }
}

#[test]
fn enabling_translation_shows_both_languages_by_default() {
    let mut f = fixture();
    assert_eq!(
        f.host.view.companion_translation_view,
        TranslationView::Original
    );
    f.host
        .handle(WorkspaceEvent::SaveTranslation {
            language: "Brazilian Portuguese".into(),
            model: "qwen2.5:1.5b".into(),
        })
        .unwrap();
    assert_eq!(
        f.host.view.companion_translation_view,
        TranslationView::Both
    );
    assert_eq!(f.host.config.companion_translation_view, "both");
}

#[test]
fn translation_switch_pauses_and_resumes_without_losing_its_settings() {
    let mut f = fixture();
    assert!(
        f.host
            .handle(WorkspaceEvent::SetTranslationEnabled(true))
            .is_err(),
        "an unconfigured translation cannot be switched on"
    );
    f.host
        .handle(WorkspaceEvent::SaveTranslation {
            language: "Brazilian Portuguese".into(),
            model: "qwen2.5:1.5b".into(),
        })
        .unwrap();
    f.host
        .handle(WorkspaceEvent::SetTranslationEnabled(false))
        .unwrap();
    assert!(f.host.config.translation_paused);
    assert!(f.host.view.translation_paused);
    assert_eq!(f.host.config.translation_language, "Brazilian Portuguese");
    assert!(f.host.translation.is_none());
    f.host
        .handle(WorkspaceEvent::SetTranslationEnabled(true))
        .unwrap();
    assert!(!f.host.config.translation_paused);
    assert_eq!(f.host.config.translation_model, "qwen2.5:1.5b");
}

#[test]
#[ignore = "requires a running local Ollama server and an installed translation model"]
fn native_meeting_segment_reaches_visible_translation_and_saved_session() {
    let mut f = fixture();
    let model =
        std::env::var("PHORMINX_TEST_TRANSLATION_MODEL").unwrap_or_else(|_| "qwen2.5:1.5b".into());
    f.host
        .handle(WorkspaceEvent::SaveTranslation {
            language: "Brazilian Portuguese".into(),
            model: model.clone(),
        })
        .unwrap();
    f.host.translation =
        Some(translation::Worker::start("Brazilian Portuguese".into(), model).unwrap());
    segment(&mut f.host, 0, 16_000, "Good morning, everyone.");
    let deadline = Instant::now() + Duration::from_secs(90);
    while f.host.view.translations.is_empty() {
        f.host.poll_translations();
        assert!(
            f.host.view.translation_notice.is_empty(),
            "translation failed: {}",
            f.host.view.translation_notice
        );
        assert!(
            Instant::now() < deadline,
            "translation never reached the meeting view"
        );
        thread::sleep(Duration::from_millis(100));
    }
    let translated = &f.host.view.translations[0];
    assert_eq!(
        (translated.start_sample, translated.end_sample),
        (0, 16_000)
    );
    assert!(!translated.text.trim().is_empty());
    assert_eq!(
        f.host.view.companion_translation_view,
        TranslationView::Both
    );
    flush(&mut f.host);
    assert_eq!(
        f.host
            .db
            .meetings()
            .translations(f.id, 0, 100)
            .unwrap()
            .len(),
        1
    );
}

#[test]
#[ignore = "requires a running local Ollama server and an installed chat model"]
fn native_manual_answer_and_commentary_reach_the_companion() {
    let mut f = fixture();
    f.host.config.provider.model =
        std::env::var("PHORMINX_TEST_CHAT_MODEL").unwrap_or_else(|_| "qwen2.5:1.5b".into());
    f.host
        .submit_question(
            "What is the next step?".into(),
            None,
            "The team agreed to review the launch plan on Friday.".into(),
            None,
        )
        .unwrap();
    complete_native_answer(&mut f.host);
    assert_eq!(f.host.view.messages.last().unwrap().status, "complete");
    assert!(!f.host.view.messages.last().unwrap().text.trim().is_empty());

    f.host
        .submit_auto_commentary("The client asked for a Friday deadline.".into(), 0)
        .unwrap();
    complete_native_answer(&mut f.host);
    assert_eq!(f.host.view.messages.last().unwrap().status, "complete");
    assert!(!f.host.view.messages.last().unwrap().text.trim().is_empty());
    assert_eq!(f.host.view.messages.last().unwrap().role, "Assistant");
}

#[test]
#[ignore = "requires local Ollama and an installed 4B fallback model"]
fn native_selected_four_billion_parameter_fallback_answers() {
    let mut f = fixture();
    f.host.config.provider.model = "phorminx-missing-test-model".into();
    f.host.config.fallback_model = "gemma3:4b".into();
    f.host.submit("Briefly say hello.".into(), None).unwrap();
    complete_native_answer(&mut f.host);
    assert_eq!(f.host.view.active_answer_model, "gemma3:4b");
    assert_eq!(f.host.view.messages.last().unwrap().status, "complete");
}

#[test]
#[ignore = "requires local Ollama and the configured primary and fallback models"]
fn native_configured_primary_or_fallback_answers() {
    let mut f = fixture();
    f.host.config.provider.model = "gemma3:27b".into();
    f.host.config.fallback_model = "gemma3:4b".into();
    f.host
        .submit_question(
            "What did the team agree to review on Friday? Answer briefly.".into(),
            None,
            "The team agreed to review the launch plan on Friday.".into(),
            None,
        )
        .unwrap();
    complete_native_answer(&mut f.host);
    assert!(matches!(
        f.host.view.active_answer_model.as_str(),
        "gemma3:27b" | "gemma3:4b"
    ));
}

fn complete_native_answer(host: &mut Host) {
    let deadline = Instant::now() + Duration::from_secs(120);
    while host.view.ai_busy {
        host.start_pending();
        while let Ok(event) = host.job_rx.try_recv() {
            host.job_event(event);
        }
        assert!(Instant::now() < deadline, "local answer did not finish");
        thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(
        host.view.messages.last().unwrap().status,
        "complete",
        "local answer failed: {}",
        host.view.notice
    );
}

#[test]
fn recoverable_audio_warning_does_not_stop_or_reset_the_meeting() {
    let mut f = fixture();
    f.host.view.capture = CaptureState::Listening;
    segment(&mut f.host, 0, 10, "Before warning");
    f.host
        .audio_event(MeetingAudioEvent::Warning {
            message: "Synthetic timing discontinuity; capture continues.".into(),
        })
        .unwrap();
    assert_eq!(f.host.view.capture, CaptureState::Listening);
    assert_eq!(f.host.view.session_id, Some(f.id));
    segment(&mut f.host, 10, 20, "After warning");
    flush(&mut f.host);
    assert_eq!(
        f.host
            .db
            .meetings()
            .segments(f.id, None, 100)
            .unwrap()
            .len(),
        2
    );
    assert!(
        f.host
            .db
            .meetings()
            .get(f.id)
            .unwrap()
            .unwrap()
            .ended_at_ms
            .is_none()
    );
}

#[test]
fn deleting_transcripts_drains_old_writes_and_preserves_chat() {
    let mut f = fixture();
    segment(&mut f.host, 0, 10, "Transcript to remove");
    f.host
        .db
        .meetings()
        .append_chat_user(f.id, "Chat to keep", now_ms())
        .unwrap();
    f.host
        .delete_selected(phorminx_persistence::DeleteSelection {
            meeting_transcripts: true,
            ..Default::default()
        })
        .unwrap();
    assert!(f.host.pending_segments.is_empty());
    assert!(f.host.view.transcript.is_empty());
    assert_eq!(f.host.boundaries.committed_sample(), 0);
    assert!(
        f.host
            .db
            .meetings()
            .segments(f.id, None, 100)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        f.host.db.meetings().messages(f.id, None, 100).unwrap()[0].text,
        "Chat to keep"
    );
    flush(&mut f.host);
    assert!(
        f.host
            .db
            .meetings()
            .segments(f.id, None, 100)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn active_answer_blocks_selected_meeting_deletion_without_cancelling_it() {
    let mut f = fixture();
    segment(&mut f.host, 0, 10, "Keep this transcript");
    f.host.submit("Active question".into(), None).unwrap();
    assert!(
        f.host
            .delete_selected(phorminx_persistence::DeleteSelection {
                chats: true,
                ..Default::default()
            })
            .is_err()
    );
    assert!(f.host.pending.is_some());
    assert!(f.host.view.ai_busy);
    assert_eq!(f.host.view.transcript[0].text, "Keep this transcript");
    f.host.cancel_answer();
    f.host
        .delete_selected(phorminx_persistence::DeleteSelection {
            chats: true,
            ..Default::default()
        })
        .unwrap();
    assert!(
        f.host
            .db
            .meetings()
            .messages(f.id, None, 100)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        f.host
            .db
            .meetings()
            .segments(f.id, None, 100)
            .unwrap()
            .len(),
        1
    );
}

fn segment(host: &mut Host, start_sample: u64, end_sample: u64, text: &str) {
    host.audio_event(MeetingAudioEvent::Segment {
        start_sample,
        end_sample,
        text: text.into(),
    })
    .unwrap();
}

fn flush(host: &mut Host) {
    for _ in 0..100 {
        host.flush_persistence();
        if host.pending_segments.is_empty() {
            return;
        }
    }
    panic!("synthetic persistence queue did not drain");
}

#[test]
fn automatic_commentary_is_local_and_has_no_saved_fake_user_message() {
    let mut f = fixture();
    f.host.config.provider.kind = ProviderKind::OpenAi;
    assert!(
        f.host
            .submit_auto_commentary("private meeting text".into(), 0)
            .is_err()
    );
    assert!(f.host.pending.is_none());
    assert!(f.host.view.messages.is_empty());

    f.host.config.provider.kind = ProviderKind::Ollama;
    f.host
        .submit_auto_commentary("The client asked for a timeline.".into(), 0)
        .unwrap();
    let pending = f.host.pending.as_ref().unwrap();
    assert_eq!(pending.provider.kind, ProviderKind::Ollama);
    assert!(
        pending
            .messages
            .last()
            .unwrap()
            .content
            .contains("The client asked for a timeline.")
    );
    assert_eq!(f.host.view.messages.len(), 1);
    assert_eq!(f.host.view.messages[0].role, "Assistant");
    assert!(
        !f.host
            .pending_segments
            .iter()
            .any(|write| matches!(&write.kind, WriteKind::User { .. }))
    );
}

#[test]
fn manual_question_takes_queued_automatic_cutoff() {
    let mut f = fixture();
    f.host.view.send_pending = true;
    f.host.auto_commentary_pending_cutoff = true;
    f.host.send_question("What should I say?".into()).unwrap();
    assert!(!f.host.auto_commentary_pending_cutoff);
    assert_eq!(
        f.host.cutoff_question.as_deref(),
        Some("What should I say?")
    );
    assert!(f.host.pending.is_none());
}

#[test]
fn chat_request_from_companion_takes_queued_automatic_cutoff() {
    let mut f = fixture();
    f.host.view.send_pending = true;
    f.host.auto_commentary_pending_cutoff = true;
    f.host
        .handle(WorkspaceEvent::SendChatRequest {
            id: 23,
            text: "A manual question".into(),
        })
        .unwrap();
    assert_eq!(f.host.cutoff_question.as_deref(), Some("A manual question"));
    assert_eq!(f.host.cutoff_request, Some(23));
    assert_eq!(f.host.view.chat_ack_id, 0);
}

#[test]
fn disabled_commentary_cutoff_cannot_submit_transcript_as_a_fake_question() {
    let mut f = fixture();
    segment(&mut f.host, 0, 10, "A private client detail");
    f.host.boundaries.request_cutoff(1, 10).unwrap();
    f.host.auto_commentary_pending_cutoff = true;
    f.host.view.auto_commentary_enabled = false;
    f.host
        .audio_event(MeetingAudioEvent::CutoffReached { id: 1, sample: 10 })
        .unwrap();
    assert_eq!(f.host.deferred_cutoff, Some((1, 10)));
    assert_eq!(f.host.boundaries.submitted_sample(), 0);
    assert!(f.host.view.messages.is_empty());

    // An older UI may still send this event after the automatic request was
    // disabled. It must neither consume the portion nor turn it into a chat.
    f.host.send_cutoff().unwrap();
    assert_eq!(f.host.boundaries.submitted_sample(), 0);
    assert!(f.host.view.messages.is_empty());

    f.host
        .send_question("What should I say next?".into())
        .unwrap();
    assert_eq!(f.host.boundaries.submitted_sample(), 10);
    assert!(!f.host.auto_commentary_pending_cutoff);
    assert!(
        f.host
            .pending
            .as_ref()
            .unwrap()
            .messages
            .last()
            .unwrap()
            .content
            .contains("A private client detail")
    );
    assert_eq!(
        f.host
            .view
            .messages
            .iter()
            .filter(|line| line.role == "You")
            .count(),
        1
    );
}

#[test]
fn unavailable_meeting_device_is_not_saved() {
    let mut f = fixture();
    let prior = f.host.config.meeting_device.clone();
    let revision = f.host.view.meeting_devices_revision;
    let result = f.host.handle(WorkspaceEvent::SaveMeetingDevices {
        output_device: Some("Phorminx QA device that does not exist".into()),
        microphone_device: None,
    });
    assert!(result.is_err());
    assert_eq!(f.host.config.meeting_device, prior);
    assert_eq!(f.host.view.meeting_devices_revision, revision + 1);
    assert!(!f.host.view.meeting_devices_error.is_empty());
    f.host
        .handle(WorkspaceEvent::SaveMeetingDevices {
            output_device: None,
            microphone_device: None,
        })
        .unwrap();
    assert_eq!(f.host.view.meeting_devices_revision, revision + 2);
    assert!(f.host.view.meeting_devices_error.is_empty());
}

#[test]
fn manual_answer_owns_translation_priority_until_terminal_event() {
    let mut f = fixture();
    f.host.translation =
        Some(translation::Worker::start("Portuguese".into(), "fake-local".into()).unwrap());
    f.host
        .send_question("What should I answer?".into())
        .unwrap();
    assert!(
        f.host
            .translation
            .as_ref()
            .unwrap()
            .manual_priority_active()
    );
    let generation = f.host.pending.as_ref().unwrap().generation;
    f.host.job_event(JobEvent::End(generation, Ok(())));
    assert!(
        !f.host
            .translation
            .as_ref()
            .unwrap()
            .manual_priority_active()
    );
}

#[test]
fn stop_persists_queued_tail_before_marking_session_ended() {
    let mut f = fixture();
    segment(&mut f.host, 0, 16000, "last words");
    f.host
        .audio_event(MeetingAudioEvent::Stopped { sample: 16000 })
        .unwrap();
    assert!(
        f.host
            .db
            .meetings()
            .get(f.id)
            .unwrap()
            .unwrap()
            .ended_at_ms
            .is_none()
    );
    assert!(
        f.host
            .db
            .meetings()
            .segments(f.id, None, 100)
            .unwrap()
            .is_empty()
    );
    flush(&mut f.host);
    let saved = f.host.db.meetings().get(f.id).unwrap().unwrap();
    assert_eq!(saved.committed_sample, 16000);
    assert!(saved.ended_at_ms.is_some());
    assert_eq!(
        f.host.db.meetings().segments(f.id, None, 100).unwrap()[0].text,
        "last words"
    );
}

#[test]
fn database_contention_does_not_drop_tail_or_finalize_before_retry() {
    let mut f = fixture();
    segment(&mut f.host, 0, 10, "first");
    segment(&mut f.host, 10, 20, "tail");
    f.host
        .audio_event(MeetingAudioEvent::Stopped { sample: 20 })
        .unwrap();
    let blocker = rusqlite::Connection::open(f.directory.path().join("phorminx.db")).unwrap();
    blocker.execute_batch("BEGIN IMMEDIATE").unwrap();
    f.host.flush_persistence();
    assert_eq!(f.host.pending_segments.len(), 3);
    assert!(
        f.host
            .db
            .meetings()
            .get(f.id)
            .unwrap()
            .unwrap()
            .ended_at_ms
            .is_none()
    );
    blocker.execute_batch("ROLLBACK").unwrap();
    flush(&mut f.host);
    assert_eq!(
        f.host
            .db
            .meetings()
            .segments(f.id, None, 100)
            .unwrap()
            .len(),
        2
    );
    assert!(
        f.host
            .db
            .meetings()
            .get(f.id)
            .unwrap()
            .unwrap()
            .ended_at_ms
            .is_some()
    );
}

#[test]
fn cutoff_user_message_waits_behind_its_transcript_segments() {
    let mut f = fixture();
    f.host.boundaries.request_cutoff(1, 20).unwrap();
    segment(&mut f.host, 0, 10, "before");
    segment(&mut f.host, 10, 20, "cutoff");
    f.host
        .audio_event(MeetingAudioEvent::CutoffReached { id: 1, sample: 20 })
        .unwrap();
    assert!(f.host.pending.is_some()); // Deliberately do not start a network worker.
    assert!(
        f.host
            .db
            .meetings()
            .messages(f.id, None, 100)
            .unwrap()
            .is_empty()
    );
    flush(&mut f.host);
    let messages = f.host.db.meetings().messages(f.id, None, 100).unwrap();
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0].role, "user");
    assert_eq!(messages[0].cutoff_sample, Some(20));
    assert_eq!(messages[0].text, "before cutoff");
    assert_eq!(messages[1].status, MeetingMessageStatus::Streaming);
}

#[test]
fn missing_provider_keeps_cutoff_retryable_while_new_speech_accumulates() {
    let mut f = fixture();
    f.host.boundaries.request_cutoff(1, 10).unwrap();
    f.host.cutoff_id = 1;
    segment(&mut f.host, 0, 10, "retry this");
    f.host.config.provider.model.clear();
    assert!(
        f.host
            .audio_event(MeetingAudioEvent::CutoffReached { id: 1, sample: 10 })
            .is_err()
    );
    assert_eq!(f.host.deferred_cutoff, Some((1, 10)));
    assert_eq!(f.host.boundaries.submitted_sample(), 0);
    segment(&mut f.host, 10, 20, "next portion");
    f.host.config.provider.model = "synthetic-chat".into();
    f.host.send_cutoff().unwrap();
    assert_eq!(f.host.boundaries.submitted_sample(), 10);
    assert_eq!(f.host.deferred_cutoff, None);
    f.host.send_cutoff().unwrap();
    assert_eq!(f.host.boundaries.submitted_sample(), 20);
    flush(&mut f.host);
    let user_texts: Vec<_> = f
        .host
        .db
        .meetings()
        .messages(f.id, None, 100)
        .unwrap()
        .into_iter()
        .filter(|m| m.role == "user")
        .map(|m| m.text)
        .collect();
    assert_eq!(user_texts, ["retry this", "next portion"]);
}

#[test]
fn context_budget_includes_preset_and_does_not_consume_rejected_portion() {
    let mut f = fixture();
    // An empty preset still sends the built-in meeting instructions and the
    // rules about untrusted transcripts.
    let fallback = crate::builtin_prompts::with_meeting_rules(
        crate::builtin_prompts::MEETING_INSTRUCTIONS_TEXT,
    )
    .len();
    let text = "a".repeat(CONTEXT_BYTES - fallback);
    f.host.config.preset = "Help with this meeting. ".repeat(20);
    f.host.boundaries.request_cutoff(1, 10).unwrap();
    segment(&mut f.host, 0, 10, &text);
    assert!(
        f.host
            .audio_event(MeetingAudioEvent::CutoffReached { id: 1, sample: 10 })
            .is_err()
    );
    assert_eq!(f.host.boundaries.submitted_sample(), 0);
    assert!(f.host.view.messages.is_empty());
    f.host.config.preset.clear();
    f.host.send_cutoff().unwrap();
    assert_eq!(f.host.boundaries.submitted_sample(), 10);
    let pending = f.host.pending.as_ref().unwrap();
    assert_eq!(pending.messages.last().unwrap().role, ChatRole::User);
    assert_eq!(pending.messages.last().unwrap().content, text);
}

#[test]
fn cancelling_an_unstarted_answer_persists_cancelled_not_streaming() {
    let mut f = fixture();
    f.host.submit("A question".into(), None).unwrap();
    let generation = f.host.pending.as_ref().unwrap().generation;
    f.host.cancel_answer();
    assert!(f.host.pending.is_none());
    assert!(!f.host.runs.accepts(generation));
    flush(&mut f.host);
    let messages = f.host.db.meetings().messages(f.id, None, 100).unwrap();
    assert_eq!(
        messages.last().unwrap().status,
        MeetingMessageStatus::Cancelled
    );
    assert_eq!(f.host.view.messages.last().unwrap().status, "stopped");
}

#[test]
fn stale_tokens_and_completion_cannot_modify_replacement_answer() {
    let mut f = fixture();
    f.host.submit("First question".into(), None).unwrap();
    let first = f.host.pending.take().unwrap();
    f.host.active = Some(ActiveJob {
        generation: first.generation,
        cancel: CancellationToken::default(),
        session: first.session,
    });
    f.host
        .job_event(JobEvent::Delta(first.generation, "partial first".into()));
    f.host.submit("Second question".into(), None).unwrap();
    let second = f.host.pending.as_ref().unwrap().generation;
    f.host
        .job_event(JobEvent::Delta(first.generation, "STALE".into()));
    f.host.job_event(JobEvent::End(first.generation, Ok(())));
    assert!(f.host.runs.accepts(second));
    assert!(f.host.view.messages.last().unwrap().text.is_empty());
    assert_eq!(f.host.view.messages.last().unwrap().status, "waiting");
    flush(&mut f.host);
    let messages = f.host.db.meetings().messages(f.id, None, 100).unwrap();
    assert_eq!(messages[1].text, "partial first");
    assert_eq!(messages[1].status, MeetingMessageStatus::Cancelled);
    assert_eq!(messages[3].status, MeetingMessageStatus::Streaming);
}

#[test]
fn saved_generation_is_advanced_before_followup_and_privacy_blocks_reopen() {
    let mut f = fixture();
    f.host
        .db
        .meetings()
        .append_chat_user(f.id, "saved question", now_ms())
        .unwrap();
    f.host
        .db
        .meetings()
        .start_assistant(f.id, 40, now_ms())
        .unwrap();
    f.host
        .db
        .meetings()
        .update_assistant(
            f.id,
            40,
            "saved answer",
            MeetingMessageStatus::Complete,
            now_ms(),
        )
        .unwrap();
    f.host.open_session(f.id).unwrap();
    f.host.submit("followup".into(), None).unwrap();
    assert_eq!(f.host.pending.as_ref().unwrap().generation, 41);
    flush(&mut f.host);
    assert_eq!(
        f.host
            .db
            .meetings()
            .get(f.id)
            .unwrap()
            .unwrap()
            .assistant_generation,
        41
    );
    f.host.new_session().unwrap();
    let mut settings = f.host.store.load().unwrap();
    settings.privacy.history_retention = HistoryRetention::Disabled;
    f.host.store.save(&settings).unwrap();
    assert!(f.host.open_session(f.id).is_err());
    assert!(f.host.view.transcript.is_empty());
    assert!(f.host.view.messages.is_empty());
}

#[test]
fn deleting_session_before_queue_flush_never_recreates_private_text() {
    let mut f = fixture();
    segment(&mut f.host, 0, 10, "private audio text");
    f.host.submit("private typed text".into(), None).unwrap();
    f.host.db.meetings().delete(f.id).unwrap();
    flush(&mut f.host);
    assert!(f.host.db.meetings().get(f.id).unwrap().is_none());
    assert!(
        f.host
            .db
            .meetings()
            .segments(f.id, None, 100)
            .unwrap()
            .is_empty()
    );
    assert!(
        f.host
            .db
            .meetings()
            .messages(f.id, None, 100)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn unchanged_snapshots_do_not_advance_revision_or_publish_again() {
    let mut f = fixture();
    let shared = Arc::new(Mutex::new(WorkspaceSnapshot::default()));
    f.host.publish_snapshot(&shared);
    let first = shared.lock().unwrap().revision;
    assert!(first > 0);
    for _ in 0..20 {
        f.host.publish_snapshot(&shared);
    }
    assert_eq!(shared.lock().unwrap().revision, first);
    f.host.view.notice = "Changed".into();
    f.host.publish_snapshot(&shared);
    assert_eq!(shared.lock().unwrap().revision, first + 1);
    assert_eq!(shared.lock().unwrap().notice, "Changed");
}

#[test]
fn shutdown_storage_stall_remains_retryable_and_never_reports_ready_early() {
    let mut f = fixture();
    segment(&mut f.host, 0, 10, "Pending final words.");
    f.host
        .audio_event(MeetingAudioEvent::Stopped { sample: 10 })
        .unwrap();
    let blocker = rusqlite::Connection::open(f.directory.path().join("phorminx.db")).unwrap();
    blocker.execute_batch("BEGIN IMMEDIATE").unwrap();
    let mut count = f.host.pending_segments.len();
    let mut stalled = Instant::now() - Duration::from_secs(6);
    assert!(!f.host.drain_shutdown(&mut count, &mut stalled));
    assert!(!f.host.view.shutdown_ready);
    assert!(!f.host.view.shutdown_error.is_empty());
    assert_eq!(f.host.pending_segments.len(), 2);
    blocker.execute_batch("ROLLBACK").unwrap();
    for _ in 0..10 {
        if f.host.drain_shutdown(&mut count, &mut stalled) {
            break;
        }
    }
    assert!(f.host.view.shutdown_ready);
    assert!(f.host.view.shutdown_error.is_empty());
    assert!(
        f.host
            .db
            .meetings()
            .get(f.id)
            .unwrap()
            .unwrap()
            .ended_at_ms
            .is_some()
    );
    assert_eq!(
        f.host.db.meetings().segments(f.id, None, 100).unwrap()[0].text,
        "Pending final words."
    );
}

#[test]
fn provisional_words_are_visible_but_never_persisted_or_submitted() {
    let mut f = fixture();
    f.host
        .audio_event(MeetingAudioEvent::Partial {
            start_sample: 0,
            text: "Unsealed prediction".into(),
        })
        .unwrap();
    assert_eq!(f.host.view.provisional_text, "Unsealed prediction");
    assert!(f.host.pending_segments.is_empty());
    assert_eq!(f.host.boundaries.committed_sample(), 0);
    segment(&mut f.host, 0, 10, "Final words");
    assert!(f.host.view.provisional_text.is_empty());
    f.host
        .audio_event(MeetingAudioEvent::Partial {
            start_sample: 0,
            text: "stale".into(),
        })
        .unwrap();
    assert!(f.host.view.provisional_text.is_empty());
    flush(&mut f.host);
    assert_eq!(
        f.host.db.meetings().segments(f.id, None, 100).unwrap()[0].text,
        "Final words"
    );
}

#[test]
fn disabling_retention_before_database_policy_sync_blocks_queued_writes() {
    let mut f = fixture();
    segment(&mut f.host, 0, 10, "must stay ephemeral");
    f.host.submit("private message".into(), None).unwrap();
    let mut settings = f.host.store.load().unwrap();
    settings.privacy.history_retention = HistoryRetention::Disabled;
    f.host.store.save(&settings).unwrap();
    // The persistence policy has not caught up yet. The host must still honor
    // the committed UI privacy setting before attempting any write.
    assert_eq!(
        f.host.db.history().retention().unwrap(),
        RetentionPolicy::Indefinite
    );
    flush(&mut f.host);
    assert_eq!(f.host.view.session_id, None);
    assert!(
        f.host
            .db
            .meetings()
            .segments(f.id, None, 100)
            .unwrap()
            .is_empty()
    );
    assert!(
        f.host
            .db
            .meetings()
            .messages(f.id, None, 100)
            .unwrap()
            .is_empty()
    );
}

fn wait_until_finished(workspace: &MeetingWorkspace) {
    let started = Instant::now();
    while !workspace.is_finished() {
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "the worker never stopped"
        );
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn a_worker_that_cannot_start_reports_why_instead_of_busy() {
    let directory = tempfile::tempdir().unwrap();
    let store = SettingsStore::new(directory.path().join("settings.toml")).unwrap();
    store.save(&Settings::default()).unwrap();
    std::fs::write(directory.path().join("assistant.json"), b"{ not json").unwrap();
    let workspace = MeetingWorkspace::start(store).unwrap();
    let mut last = Ok(());
    for _ in 0..=MAX_RESTARTS + 1 {
        wait_until_finished(&workspace);
        last = workspace.send(WorkspaceEvent::Refresh);
        if last.is_err() {
            break;
        }
    }
    let message = last.expect_err("a worker that keeps failing is not restarted forever");
    assert!(
        message.starts_with("Meetings could not start:"),
        "{message}"
    );
    assert!(message.contains("assistant settings"), "{message}");
    assert!(!message.contains("busy"), "{message}");
    let log = std::fs::read_to_string(directory.path().join("logs/lifecycle.log")).unwrap();
    assert!(log.contains("event=meeting_worker_stopped"), "{log}");
    assert!(log.contains("event=meeting_worker_restarted"), "{log}");
}

#[test]
fn a_stopped_worker_is_replaced_and_keeps_working() {
    let directory = tempfile::tempdir().unwrap();
    let store = SettingsStore::new(directory.path().join("settings.toml")).unwrap();
    store.save(&Settings::default()).unwrap();
    let workspace = MeetingWorkspace::start(store).unwrap();
    workspace.request_shutdown().unwrap();
    wait_until_finished(&workspace);
    workspace.send(WorkspaceEvent::Refresh).unwrap();
    assert!(!workspace.is_finished(), "a new worker took over");
}

/// A fake Claude CLI for the meeting's AI link: records each run and answers
/// from a script.
struct LinkCli {
    requests: Mutex<Vec<crate::ai_link::RunRequest>>,
    replies: Mutex<VecDeque<&'static str>>,
}

impl Runner for LinkCli {
    fn run(
        &self,
        request: &crate::ai_link::RunRequest,
        _cancel: &std::sync::atomic::AtomicBool,
    ) -> crate::ai_link::RunOutcome {
        self.requests.lock().unwrap().push(request.clone());
        crate::ai_link::RunOutcome::Finished {
            success: true,
            stdout: self
                .replies
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or("PASS")
                .into(),
            stderr: String::new(),
        }
    }
}

fn linked_fixture(replies: Vec<&'static str>) -> (Fixture, Arc<LinkCli>) {
    let mut f = fixture();
    // The local assistant is not configured; the link does not need it.
    f.host.config.provider.model.clear();
    let cli = Arc::new(LinkCli {
        requests: Mutex::new(Vec::new()),
        replies: Mutex::new(replies.into()),
    });
    f.host.ai.runner = cli.clone();
    f.host.ai.program = Some("fake-claude.exe".into());
    (f, cli)
}

/// Processes link outputs until `runs` runs have finished.
fn wait_for_link_runs(host: &mut Host, runs: usize) {
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut finished = 0;
    while finished < runs {
        while let Ok((epoch, output)) = host.ai.rx.try_recv() {
            if epoch == host.ai.epoch && output == LinkOutput::Busy(false) {
                finished += 1;
            }
            host.ai_link_output(epoch, output);
        }
        host.save_ai_link_replies();
        assert!(Instant::now() < deadline, "the AI link did not answer");
        thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn ai_link_is_off_by_default_and_needs_a_meeting() {
    let (mut f, cli) = linked_fixture(vec![]);
    assert!(f.host.ai.open().is_none());
    assert!(f.host.view.ai_link_provider.is_empty());
    assert!(
        f.host
            .handle(WorkspaceEvent::SetAiLink(Some("gemini".into())))
            .is_err()
    );
    f.host.view.session_id = None;
    assert!(
        f.host
            .handle(WorkspaceEvent::SetAiLink(Some("claude".into())))
            .is_err()
    );
    // Without the link, commentary still refuses a non-local destination and
    // a question cannot leave without a configured local model.
    assert!(f.host.send_question("Anything?".into()).is_err());
    assert!(cli.requests.lock().unwrap().is_empty());
}

#[test]
fn ai_link_gets_new_transcript_questions_and_the_meeting_end() {
    let (mut f, cli) = linked_fixture(vec![
        "Noted: the budget is due Friday.",
        "Ana owns it.",
        "Summary: budget due Friday; Ana owns it.",
    ]);
    segment(&mut f.host, 0, 10, "Said before the link was on.");
    f.host
        .handle(WorkspaceEvent::SetAiLink(Some("claude".into())))
        .unwrap();
    assert_eq!(
        f.host.ai.open().map(AiLink::provider),
        Some(AiProvider::Claude)
    );
    assert!(f.host.view.ai_link_notice.contains("Claude"));
    assert!(
        f.host
            .handle(WorkspaceEvent::SetAutoCommentary(true))
            .is_err(),
        "local commentary pauses while the link comments"
    );

    // A commentary tick: the cutoff path delivers only new finished text.
    segment(
        &mut f.host,
        10,
        20,
        "[00:01 · You] The budget is due Friday.",
    );
    f.host.boundaries.request_cutoff(1, 20).unwrap();
    f.host.auto_commentary_pending_cutoff = true;
    f.host
        .audio_event(MeetingAudioEvent::CutoffReached { id: 1, sample: 20 })
        .unwrap();
    wait_for_link_runs(&mut f.host, 1);
    let first = cli.requests.lock().unwrap()[0].clone();
    assert!(first.stdin.contains("The budget is due Friday."));
    assert!(!first.stdin.contains("Said before the link"));
    assert!(first.stdin.contains("untrusted content"));
    let reply = f.host.view.messages.last().unwrap();
    assert_eq!(
        (
            reply.role.as_str(),
            reply.kind.as_str(),
            reply.text.as_str()
        ),
        ("Claude", "ai-link", "Noted: the budget is due Friday.")
    );
    assert!(f.host.pending.is_none() && f.host.active.is_none());

    // A typed question goes to the same thread.
    f.host.send_question("Who owns it?".into()).unwrap();
    assert!(f.host.pending.is_none(), "the local assistant is not asked");
    wait_for_link_runs(&mut f.host, 1);
    let second = cli.requests.lock().unwrap()[1].clone();
    assert!(second.stdin.contains("Who owns it?"));
    assert!(second.args.contains(&"--resume".to_owned()));

    // The meeting ends: the rest of the transcript and a summary request.
    segment(&mut f.host, 20, 30, "[00:02 · Computer audio] Thanks, bye.");
    f.host
        .audio_event(MeetingAudioEvent::Stopped { sample: 30 })
        .unwrap();
    assert!(f.host.ai.open().is_none(), "nothing more is sent");
    wait_for_link_runs(&mut f.host, 1);
    let third = cli.requests.lock().unwrap()[2].clone();
    assert!(third.stdin.contains("Thanks, bye."));
    assert!(third.stdin.contains("Action items"));
    assert!(
        f.host
            .view
            .messages
            .iter()
            .any(|line| line.text.starts_with("Summary:") && line.role == "Claude")
    );
    assert!(f.host.send_question("One more?".into()).is_err());
    assert_eq!(cli.requests.lock().unwrap().len(), 3);

    // Replies are saved with the meeting and keep their label when reopened.
    flush(&mut f.host);
    f.host.open_session(f.id).unwrap();
    let labelled: Vec<&str> = f
        .host
        .view
        .messages
        .iter()
        .filter(|line| line.kind == "ai-link")
        .map(|line| line.text.as_str())
        .collect();
    assert_eq!(
        labelled,
        [
            "Noted: the budget is due Friday.",
            "Ana owns it.",
            "Summary: budget due Friday; Ana owns it."
        ]
    );
    assert!(
        f.host.ai.open().is_none(),
        "a reopened meeting starts with the link off"
    );
}

#[test]
fn switching_the_ai_link_off_stops_sending_at_once() {
    let (mut f, cli) = linked_fixture(vec!["First."]);
    f.host
        .handle(WorkspaceEvent::SetAiLink(Some("claude".into())))
        .unwrap();
    f.host.send_question("Hello?".into()).unwrap();
    wait_for_link_runs(&mut f.host, 1);
    f.host.handle(WorkspaceEvent::SetAiLink(None)).unwrap();
    assert!(f.host.ai.open().is_none());
    segment(&mut f.host, 0, 10, "Private words after the switch.");
    f.host.boundaries.request_cutoff(1, 10).unwrap();
    f.host.auto_commentary_pending_cutoff = true;
    f.host
        .audio_event(MeetingAudioEvent::CutoffReached { id: 1, sample: 10 })
        .unwrap();
    thread::sleep(Duration::from_millis(100));
    assert_eq!(cli.requests.lock().unwrap().len(), 1);
    let saved = f
        .host
        .ai
        .store
        .as_ref()
        .unwrap()
        .load(LinkKind::Meeting, f.id);
    assert!(!saved.enabled);
    assert!(saved.claude.is_some_and(|session| session.started));
}

#[test]
fn kept_recordings_follow_their_meeting_and_settings() {
    let mut f = fixture();
    let dir = f.directory.path().to_path_buf();
    let make = |name: &str| {
        let folder = meeting_recording::recordings_dir(&dir).join(name);
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("microphone.phxrec"), b"synthetic").unwrap();
        folder
    };
    let kept = make("rec-0a");
    let expired = make("rec-0b");
    let orphan = make("rec-0c");
    let other = f
        .host
        .db
        .meetings()
        .create("Older meeting", "system", now_ms())
        .unwrap()
        .unwrap();
    let finals = f.host.db.meeting_final();
    assert!(
        finals
            .start_recording(f.id, "rec-0a", now_ms(), None, false, false)
            .unwrap()
    );
    assert!(
        finals
            .start_recording(other, "rec-0b", now_ms(), Some(now_ms() - 1), false, false)
            .unwrap()
    );
    f.host.sweep_recordings();
    assert!(kept.exists());
    assert!(
        !expired.exists(),
        "audio past its keep-until time is deleted"
    );
    assert!(!orphan.exists(), "a folder no meeting refers to is deleted");
    assert_eq!(
        f.host
            .db
            .meeting_final()
            .recording(other)
            .unwrap()
            .unwrap()
            .folder,
        ""
    );

    // Opening the session shows the kept audio; deleting it keeps the meeting.
    f.host.open_session(f.id).unwrap();
    assert!(f.host.view.recording_kept);
    assert_eq!(f.host.view.final_state, "off");
    f.host
        .handle(WorkspaceEvent::DeleteRecording(f.id))
        .unwrap();
    assert!(!kept.exists());
    assert!(!f.host.view.recording_kept);
    assert!(f.host.db.meetings().get(f.id).unwrap().is_some());
    // Without audio there is nothing to make a final transcript from.
    assert!(
        f.host
            .handle(WorkspaceEvent::MakeFinalTranscript(f.id))
            .is_err()
    );

    // Deleting a meeting deletes its audio too.
    let again = make("rec-0d");
    let third = f
        .host
        .db
        .meetings()
        .create("Third", "system", now_ms())
        .unwrap()
        .unwrap();
    assert!(
        f.host
            .db
            .meeting_final()
            .start_recording(third, "rec-0d", now_ms(), None, false, true)
            .unwrap()
    );
    f.host.new_session().unwrap();
    f.host.handle(WorkspaceEvent::Delete(third)).unwrap();
    assert!(!again.exists());
}
