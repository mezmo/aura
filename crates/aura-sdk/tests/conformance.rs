//! The conformance cases: recorded frames from the server and the outcome
//! each leads to, kept in files any port of the SDK reads. This runner reads
//! them for the Rust SDK. The format is in `sdk/conformance/README.md`.
//!
//! Each case is live, hosted or red. A live case runs in a plain `cargo
//! test`. A hosted case serves tools on a host, so it runs with the
//! `hosted-tools` feature and is ignored without it. A red case is ignored
//! until the fill card that writes what it checks moves it to the live
//! list. `cargo test -p aura-sdk --features hosted-tools --test
//! conformance -- --include-ignored` runs them all.

#[path = "conformance/case.rs"]
mod case;
#[path = "conformance/check.rs"]
mod check;
#[path = "conformance/operations.rs"]
mod operations;
#[path = "conformance/render.rs"]
mod render;
#[path = "conformance/server.rs"]
mod server;
#[path = "conformance/tls.rs"]
mod tls;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use aura_runtime_proto::aura::runtime::v1 as pb;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::case::{Case, Clock, Operations, conformance_dir, frames_file, read_json};
use crate::operations::Program;
use crate::server::TestServer;
use crate::tls::CaseCertificates;

/// How long a case may take before it counts as stuck: on the paused clock,
/// time that only passes when every task waits.
fn time_limit(clock: Clock) -> Duration {
    match clock {
        Clock::Real => Duration::from_secs(60),
        Clock::Paused => Duration::from_secs(3600),
    }
}

/// How far the paused clock moves between two moments of real time given
/// to loopback I/O.
const PAUSED_CLOCK_STEP: Duration = Duration::from_millis(100);

/// The real time given to loopback I/O at each step of the paused clock.
const LOOPBACK_LANDING_TIME: Duration = Duration::from_millis(2);

/// Moves the paused clock on in steps, and at each step keeps the runtime
/// busy for a moment of real time, polling its sockets between yields.
///
/// Tokio moves a paused clock on to the next timer as soon as every task
/// waits, and a task waiting on a socket counts as waiting while the
/// kernel is still delivering what was sent to it: on macOS, loopback
/// delivery is not done by the time the runtime looks. Without this, a TCP
/// connect's timeout fires before the connection is made, and a stream's
/// silence timer before its message arrives. With it, the clock passes a
/// timer only after what was in flight at the step before has landed.
async fn let_loopback_io_land_at_each_clock_step() {
    loop {
        let landed_by = std::time::Instant::now() + LOOPBACK_LANDING_TIME;
        while std::time::Instant::now() < landed_by {
            tokio::task::yield_now().await;
        }
        tokio::time::sleep(PAUSED_CLOCK_STEP).await;
    }
}

fn run_case(name: &str) {
    let case = Case::load(name);
    let mut runtime = tokio::runtime::Builder::new_current_thread();
    runtime.enable_all();
    if case.clock == Clock::Paused {
        runtime.start_paused(true);
    }
    let runtime = runtime.build().expect("a test runtime");
    runtime.block_on(async {
        let loopback_landing = (case.clock == Clock::Paused)
            .then(|| tokio::spawn(let_loopback_io_land_at_each_clock_step()));
        let certificates = case
            .tls
            .as_ref()
            .map(|tls| CaseCertificates::new(name, tls));
        let started = tokio::time::Instant::now();
        let server = TestServer::start(
            &case.server,
            case.unanswered_connections,
            certificates
                .as_ref()
                .map(|certificates| Arc::clone(&certificates.server_config)),
            started,
        )
        .await;
        let mut program = Program::new(
            &case.client,
            server.url.clone(),
            certificates.map(|certificates| certificates.root_store_file),
        );
        let work = async {
            match &case.operations {
                Operations::One(op) => program.run(op).await,
                Operations::Many(ops) => {
                    let mut results = Vec::new();
                    for op in ops {
                        results.push(program.run(op).await);
                    }
                    Value::Array(results)
                }
            }
        };
        let actual = tokio::time::timeout(time_limit(case.clock), work)
            .await
            .unwrap_or_else(|_| panic!("case {name}: still running after its time limit"));
        check::results(name, &case.expect.result, &actual);
        if let Some(expected) = &case.expect.calls {
            check::calls(name, expected, &server.calls());
        }
        if let Some(loopback_landing) = loopback_landing {
            loopback_landing.abort();
        }
    });
}

macro_rules! cases {
    (
        live: { $($live_test:ident => $live_name:literal,)* }
        hosted: { $($hosted_test:ident => $hosted_name:literal,)* }
        red: { $($red_test:ident => $red_name:literal,)* }
    ) => {
        const CASE_NAMES: &[&str] = &[$($live_name,)* $($hosted_name,)* $($red_name,)*];
        $(
            #[test]
            fn $live_test() {
                run_case($live_name);
            }
        )*
        $(
            #[test]
            #[cfg_attr(
                not(feature = "hosted-tools"),
                ignore = "serves tools on a host, which the `hosted-tools` feature adds"
            )]
            fn $hosted_test() {
                run_case($hosted_name);
            }
        )*
        $(
            #[test]
            #[ignore = "red until a fill card writes what it checks"]
            fn $red_test() {
                run_case($red_name);
            }
        )*
    };
}

cases! {
    live: {
        b10_a_follow_open_that_never_answers_reopens_after_45s => "b10-a-follow-open-that-never-answers-reopens-after-45s",
        b10_a_run_watch_open_that_never_answers_reopens_after_45s => "b10-a-run-watch-open-that-never-answers-reopens-after-45s",
        b10_a_session_watch_open_that_never_answers_reopens_after_45s => "b10-a-session-watch-open-that-never-answers-reopens-after-45s",
        b10_a_message_of_a_newer_kind_alone_counts_as_sent => "b10-a-message-of-a-newer-kind-alone-counts-as-sent",
        b10_a_message_of_a_newer_kind_is_skipped_on_a_follow => "b10-a-message-of-a-newer-kind-is-skipped-on-a-follow",
        b10_a_message_of_a_newer_kind_is_skipped_on_the_run_watch => "b10-a-message-of-a-newer-kind-is-skipped-on-the-run-watch",
        b10_a_message_of_a_newer_kind_is_skipped_on_the_session_watch => "b10-a-message-of-a-newer-kind-is-skipped-on-the-session-watch",
        b10_heartbeats_keep_a_stream_open => "b10-heartbeats-keep-a-stream-open",
        b10_run_watch_silence_reopens => "b10-run-watch-silence-reopens",
        b10_session_follow_silence_heartbeats_and_newer_kinds => "b10-session-follow-silence-heartbeats-and-newer-kinds",
        b10_session_watch_silence_reopens => "b10-session-watch-silence-reopens",
        b10_silence_reopens_after_45s => "b10-silence-reopens-after-45s",
        b11_a_closing_naming_a_blank_or_zero_event_is_unexpected => "b11-a-closing-naming-a-blank-or-zero-event-is-unexpected",
        b11_a_closing_session_follow_reopens_after_it => "b11-a-closing-session-follow-reopens-after-it",
        b11_a_closing_watch_reopens => "b11-a-closing-watch-reopens",
        b11_a_closing_without_resume_after_reopens_after_the_last_event => "b11-a-closing-without-resume-after-reopens-after-the-last-event",
        b11_a_filter_skips_numbers_without_a_gap => "b11-a-filter-skips-numbers-without-a-gap",
        b11_a_filtered_follow_reads_the_ending_and_gaps => "b11-a-filtered-follow-reads-the-ending-and-gaps",
        b11_a_filtered_follow_sends_its_filter_on_every_open => "b11-a-filtered-follow-sends-its-filter-on-every-open",
        b11_a_filtered_session_follow_sends_its_filter_on_every_open => "b11-a-filtered-session-follow-sends-its-filter-on-every-open",
        b11_a_follow_keeps_the_last_filter_called => "b11-a-follow-keeps-the-last-filter-called",
        b11_a_follow_sends_skip_types => "b11-a-follow-sends-skip-types",
        b11_a_refused_filter_ends_the_follow => "b11-a-refused-filter-ends-the-follow",
        b11_a_run_watch_keeps_the_last_filter_called => "b11-a-run-watch-keeps-the-last-filter-called",
        b11_a_run_watch_sends_its_filter_on_every_open => "b11-a-run-watch-sends-its-filter-on-every-open",
        b11_a_session_follow_keeps_the_last_filter_called => "b11-a-session-follow-keeps-the-last-filter-called",
        b11_a_session_follow_sends_skip_types => "b11-a-session-follow-sends-skip-types",
        b11_a_gap_leaves_the_position_at_the_last_event => "b11-a-gap-leaves-the-position-at-the-last-event",
        b11_closing_before_any_event_resumes_where_it_opened => "b11-closing-before-any-event-resumes-where-it-opened",
        b11_gap_is_passed_on => "b11-gap-is-passed-on",
        b11_run_watch_resync => "b11-run-watch-resync",
        b11_stream_closing_names_where_to_reopen => "b11-stream-closing-names-where-to-reopen",
        b11_stream_closing_reopens_after_it => "b11-stream-closing-reopens-after-it",
        b12_a_call_past_its_tool_limit_reads_as_a_failed_tool => "b12-a-call-past-its-tool-limit-reads-as-a-failed-tool",
        b12_a_cancelled_run => "b12-a-cancelled-run",
        b12_a_single_agent_run => "b12-a-single-agent-run",
        b12_an_event_with_no_kind_is_an_error => "b12-an-event-with-no-kind-is-an-error",
        b12_an_orchestrated_run_keeps_agents_apart => "b12-an-orchestrated-run-keeps-agents-apart",
        b12_kinds_newer_than_the_client => "b12-kinds-newer-than-the-client",
        b12_parked_and_failed_endings => "b12-parked-and-failed-endings",
        b12_reasoning_is_kept_apart_by_agent => "b12-reasoning-is-kept-apart-by-agent",
        b12_the_run_watch_reads_events_alike => "b12-the-run-watch-reads-events-alike",
        b13_a_finished_run_answers => "b13-a-finished-run-answers",
        b13_a_gap_in_a_cancelled_run => "b13-a-gap-in-a-cancelled-run",
        b13_a_gap_that_took_completed => "b13-a-gap-that-took-completed",
        b13_a_gap_that_took_only_text => "b13-a-gap-that-took-only-text",
        b13_a_partial_keeps_every_agents_text => "b13-a-partial-keeps-every-agents-text",
        b13_a_reply_reads_from_the_start => "b13-a-reply-reads-from-the-start",
        b13_an_orchestrated_run_answers => "b13-an-orchestrated-run-answers",
        b13_completed_before_cancelled_is_not_success => "b13-completed-before-cancelled-is-not-success",
        b13_failed_and_parked_replies => "b13-failed-and-parked-replies",
        b13_the_answer_is_the_completed_content => "b13-the-answer-is-the-completed-content",
        b14_a_change_after_a_resync_is_unexpected => "b14-a-change-after-a-resync-is-unexpected",
        b14_a_change_before_the_snapshot_is_unexpected => "b14-a-change-before-the-snapshot-is-unexpected",
        b14_a_change_first_on_a_reopened_stream_is_unexpected => "b14-a-change-first-on-a-reopened-stream-is-unexpected",
        b14_a_change_of_an_older_run_keeps_the_newest_labels => "b14-a-change-of-an-older-run-keeps-the-newest-labels",
        b14_a_change_without_its_run_or_row => "b14-a-change-without-its-run-or-row",
        b14_a_new_snapshot_drops_missing_sessions => "b14-a-new-snapshot-drops-missing-sessions",
        b14_resync_starts_over => "b14-resync-starts-over",
        b14_snapshot_then_each_change => "b14-snapshot-then-each-change",
        b15_a_cancel_that_stopped_the_run => "b15-a-cancel-that-stopped-the-run",
        b15_every_outcome_and_status => "b15-every-outcome-and-status",
        b15_every_other_refusal_is_internal => "b15-every-other-refusal-is-internal",
        b15_outcome_zero_with_a_run_not_ended => "b15-outcome-zero-with-a-run-not-ended",
        b15_outcome_zero_with_an_ended_run => "b15-outcome-zero-with-an-ended-run",
        b15_what_a_cancel_answer_can_be => "b15-what-a-cancel-answer-can-be",
        b16_a_listed_run_with_no_id_is_transport => "b16-a-listed-run-with-no-id-is-transport",
        b16_a_listing_that_never_reached_aura_is_transport => "b16-a-listing-that-never-reached-aura-is-transport",
        b16_history_of_a_session => "b16-history-of-a-session",
        b16_history_refusals => "b16-history-refusals",
        b16_recording_a_reply => "b16-recording-a-reply",
        b16_runs_ordered_by_start_before_id => "b16-runs-ordered-by-start-before-id",
        b16_runs_started_in_one_millisecond => "b16-runs-started-in-one-millisecond",
        b17_a_change_run_with_status_zero_is_unexpected => "b17-a-change-run-with-status-zero-is-unexpected",
        b17_a_lane_session_in_a_summary => "b17-a-lane-session-in-a-summary",
        b17_a_no_row_change_run_with_status_zero_is_unexpected => "b17-a-no-row-change-run-with-status-zero-is-unexpected",
        b17_a_snapshot_run_with_status_zero_is_unexpected => "b17-a-snapshot-run-with-status-zero-is-unexpected",
        b17_a_snapshot_without_a_sessions_newest_run_is_unexpected => "b17-a-snapshot-without-a-sessions-newest-run-is-unexpected",
        b17_an_older_run_change_with_an_idle_row_is_unexpected => "b17-an-older-run-change-with-an-idle-row-is-unexpected",
        b17_every_session_state => "b17-every-session-state",
        b17_reading_a_run_summary => "b17-reading-a-run-summary",
        b17_session_idle_is_unexpected => "b17-session-idle-is-unexpected",
        b17_session_lane_form_is_unexpected => "b17-session-lane-form-is-unexpected",
        b17_session_zero_is_unexpected => "b17-session-zero-is-unexpected",
        b18_how_an_ending_prints => "b18-how-an-ending-prints",
        b19_a_claim_token_never_prints => "b19-a-claim-token-never-prints",
        b19_follow_refusal_words_hold_no_secret => "b19-follow-refusal-words-hold-no-secret",
        b19_refusal_words_hold_no_secret => "b19-refusal-words-hold-no-secret",
        b19_secret_urls_are_sent_whole => "b19-secret-urls-are-sent-whole",
        b19_secrets_never_print => "b19-secrets-never-print",
        b19_the_base_url_is_a_secret => "b19-the-base-url-is-a-secret",
        b19_unexpected_response_words_hold_no_secret => "b19-unexpected-response-words-hold-no-secret",
        b19_watch_refusal_words_hold_no_secret => "b19-watch-refusal-words-hold-no-secret",
        b23_a_history_built_from_messages_keeps_their_order => "b23-a-history-built-from-messages-keeps-their-order",
        b23_a_history_capped_at_its_newest_turns => "b23-a-history-capped-at-its-newest-turns",
        b24_a_listing_that_never_reached_aura_is_transport => "b24-a-listing-that-never-reached-aura-is-transport",
        b24_a_listing_with_no_labels_sends_nothing => "b24-a-listing-with-no-labels-sends-nothing",
        b24_a_session_id_from_each_form_of_name => "b24-a-session-id-from-each-form-of-name",
        b24_listing_refusals => "b24-listing-refusals",
        b24_runs_with_labels => "b24-runs-with-labels",
        b26_a_listing_that_never_reached_aura_is_transport => "b26-a-listing-that-never-reached-aura-is-transport",
        b26_a_listing_with_no_agent_lists_every_run => "b26-a-listing-with-no-agent-lists-every-run",
        b26_listing_refusals => "b26-listing-refusals",
        b26_runs_of_one_agent_page_by_page => "b26-runs-of-one-agent-page-by-page",
        b27_a_queue_aura_cannot_take_is_an_invalid_request => "b27-a-queue-aura-cannot-take-is-an-invalid-request",
        b27_a_queued_run_replies_once_its_turn_comes => "b27-a-queued-run-replies-once-its-turn-comes",
        b27_a_run_cancelled_while_it_waits => "b27-a-run-cancelled-while-it-waits",
        b27_a_start_that_queues_and_one_that_refuses => "b27-a-start-that-queues-and-one-that-refuses",
        b28_a_key_the_program_gave_finds_the_run => "b28-a-key-the-program-gave-finds-the-run",
        b28_a_start_tried_three_times_is_transport => "b28-a-start-tried-three-times-is-transport",
        b28_a_start_whose_connection_drops_is_sent_again_with_its_key => "b28-a-start-whose-connection-drops-is-sent-again-with-its-key",
        b28_an_answer_is_never_sent_again => "b28-an-answer-is-never-sent-again",
        b28_every_start_sends_a_key => "b28-every-start-sends-a-key",
        b28_what_an_idempotency_key_is => "b28-what-an-idempotency-key-is",
        b29_a_start_sends_its_instructions => "b29-a-start-sends-its-instructions",
        b29_instructions_refused_before_sending => "b29-instructions-refused-before-sending",
        b30_a_rebuilt_history_keeps_each_prompts_author => "b30-a-rebuilt-history-keeps-each-prompts-author",
        b30_a_recorded_or_capped_history_keeps_each_author => "b30-a-recorded-or-capped-history-keeps-each-author",
        b30_a_start_sends_each_messages_author => "b30-a-start-sends-each-messages-author",
        b30_an_author_refused_before_sending => "b30-an-author-refused-before-sending",
        b31_a_start_sends_its_mcp_servers_with_their_headers => "b31-a-start-sends-its-mcp-servers-with-their-headers",
        b31_an_accepted_holds_what_the_start_gave => "b31-an-accepted-holds-what-the-start-gave",
        b31_mcp_values_refused_before_sending => "b31-mcp-values-refused-before-sending",
        b32_a_client_tool_named_twice_is_refused => "b32-a-client-tool-named-twice-is-refused",
        b32_a_gap_beside_client_tool_calls_loses_the_reply => "b32-a-gap-beside-client-tool-calls-loses-the-reply",
        b32_a_rebuilt_conversation_leaves_out_a_run_that_called_client_tools => "b32-a-rebuilt-conversation-leaves-out-a-run-that-called-client-tools",
        b32_a_run_that_calls_client_tools_replies_with_the_calls => "b32-a-run-that-calls-client-tools-replies-with-the-calls",
        b32_a_start_offers_client_tools => "b32-a-start-offers-client-tools",
        b32_an_accepted_holds_the_client_tools_offered => "b32-an-accepted-holds-the-client-tools-offered",
        b32_an_agent_that_takes_no_client_tools_refuses_them => "b32-an-agent-that-takes-no-client-tools-refuses-them",
        b32_handing_back_results_sends_the_exchange => "b32-handing-back-results-sends-the-exchange",
        b32_recording_keeps_the_client_tool_results => "b32-recording-keeps-the-client-tool-results",
        b33_a_deny_sends_its_reason => "b33-a-deny-sends-its-reason",
        b33_a_pending_approval_reads_as_its_own_event => "b33-a-pending-approval-reads-as-its-own-event",
        b33_a_pending_approval_with_a_blank_tool_is_unexpected => "b33-a-pending-approval-with-a-blank-tool-is-unexpected",
        b33_a_pending_approval_with_no_decision_id_is_unexpected => "b33-a-pending-approval-with-no-decision-id-is-unexpected",
        b33_a_run_answers_an_approval_it_waits_on => "b33-a-run-answers-an-approval-it-waits-on",
        b33_an_allow_sends_the_run_and_the_decision => "b33-an-allow-sends-the-run-and-the-decision",
        b33_answer_refusals_by_code => "b33-answer-refusals-by-code",
        b33_blank_decision_ids_and_denial_reasons_refused => "b33-blank-decision-ids-and-denial-reasons-refused",
        b34_a_start_from_the_session_sends_its_prompt_alone => "b34-a-start-from-the-session-sends-its-prompt-alone",
        b34_a_start_from_the_session_with_history_is_refused => "b34-a-start-from-the-session-with-history-is-refused",
        b34_an_accepted_names_its_history_source => "b34-an-accepted-names-its-history-source",
        b35_a_reset_leaves_the_claims_token => "b35-a-reset-leaves-the-claims-token",
        b35_a_session_follow_passes_the_reset_on_in_its_place => "b35-a-session-follow-passes-the-reset-on-in-its-place",
        b37_a_dropped_answer_is_tried_again_and_finds_its_run => "b37-a-dropped-answer-is-tried-again-and-finds-its-run",
        b37_a_policy_is_refused_or_makes_one_try => "b37-a-policy-is-refused-or-makes-one-try",
        b37_a_policy_sets_the_deadline_the_waits_and_the_window => "b37-a-policy-sets-the-deadline-the-waits-and-the-window",
        b37_no_try_begins_when_its_wait_would_end_at_the_window => "b37-no-try-begins-when-its-wait-would-end-at-the-window",
        b37_a_refusal_or_an_unreadable_answer_ends_the_tries => "b37-a-refusal-or-an-unreadable-answer-ends-the-tries",
        b37_a_try_past_its_deadline_is_tried_again => "b37-a-try-past-its-deadline-is-tried-again",
        b37_tries_past_their_deadline_end_unanswered => "b37-tries-past-their-deadline-end-unanswered",
        b37_waits_double_up_to_15s_and_no_try_begins_past_60s => "b37-waits-double-up-to-15s-and-no-try-begins-past-60s",
        b38_a_first_round_past_the_most_runs_is_refused => "b38-a-first-round-past-the-most-runs-is-refused",
        b38_a_refused_start_ends_the_rounds_naming_its_round => "b38-a-refused-start-ends-the-rounds-naming-its-round",
        b38_a_reply_that_cannot_be_read_ends_the_rounds => "b38-a-reply-that-cannot-be-read-ends-the-rounds",
        b38_a_round_key_too_long_is_sent_unkeyed_and_tried_once => "b38-a-round-key-too-long-is-sent-unkeyed-and-tried-once",
        b38_a_run_found_by_its_key_is_handed_over_as_found => "b38-a-run-found-by-its-key-is-handed-over-as-found",
        b38_a_run_that_calls_a_tool_gets_its_results_in_the_next_round => "b38-a-run-that-calls-a-tool-gets-its-results-in-the-next-round",
        b38_a_start_from_the_session_ends_with_its_calls => "b38-a-start-from-the-session-ends-with-its-calls",
        b38_rounds_started_later_are_keyed_and_numbered_from_their_first_round => "b38-rounds-started-later-are-keyed-and-numbered-from-their-first-round",
        b38_rounds_started_later_end_at_the_most_runs => "b38-rounds-started-later-end-at-the-most-runs",
        b38_the_most_runs_end_the_rounds_with_the_calling_reply => "b38-the-most-runs-end-the-rounds-with-the-calling-reply",
        b38_the_programs_failure_ends_the_rounds_before_the_reply => "b38-the-programs-failure-ends-the-rounds-before-the-reply",
        b38_with_a_policy_a_dropped_round_start_is_tried_again_with_its_key => "b38-with-a-policy-a-dropped-round-start-is-tried-again-with-its-key",
        b39_a_listing_not_answered_is_tried_again_from_its_first_page => "b39-a-listing-not-answered-is-tried-again-from-its-first-page",
        b39_a_policy_is_refused_or_makes_one_try => "b39-a-policy-is-refused-or-makes-one-try",
        b39_a_refusal_or_an_unreadable_listing_ends_the_tries => "b39-a-refusal-or-an-unreadable-listing-ends-the-tries",
        b39_a_run_without_a_group_key_is_handed_back_apart => "b39-a-run-without-a-group-key-is-handed-back-apart",
        b39_groups_are_refused_before_anything_is_sent => "b39-groups-are-refused-before-anything-is-sent",
        b39_the_newest_run_of_each_group_with_its_round => "b39-the-newest-run-of-each-group-with-its-round",
        b39_the_window_leaves_out_a_group_whose_first_run_started_before_it => "b39-the-window-leaves-out-a-group-whose-first-run-started-before-it",
        b39_tries_never_answered_end_unanswered => "b39-tries-never-answered-end-unanswered",
        b40_a_newer_kind_is_kept_and_no_kind_is_an_error => "b40-a-newer-kind-is-kept-and-no-kind-is-an-error",
        b40_an_open_that_never_reached_aura_is_tried_again => "b40-an-open-that-never-reached-aura-is-tried-again",
        b40_a_runtime_watch_reopens_after_a_drop_or_an_end => "b40-a-runtime-watch-reopens-after-a-drop-or-an-end",
        b40_a_runtime_watch_sends_its_filter_on_every_open => "b40-a-runtime-watch-sends-its-filter-on-every-open",
        b40_a_runtime_watch_sends_skip_types => "b40-a-runtime-watch-sends-skip-types",
        b40_a_silent_runtime_watch_reopens_after_45s => "b40-a-silent-runtime-watch-reopens-after-45s",
        b40_a_value_not_in_the_form_aura_gives_is_unexpected => "b40-a-value-not-in-the-form-aura-gives-is-unexpected",
        b40_reading_each_kind => "b40-reading-each-kind",
        b40_refusals_by_code => "b40-refusals-by-code",
        b40_refusals_by_code_at_open_over_grpc => "b40-refusals-by-code-at-open-over-grpc",
        b40_words_newer_than_the_client => "b40-words-newer-than-the-client",
        b1_env_an_empty_root_store_is_not_built => "b1-env-an-empty-root-store-is-not-built",
        b1_env_blank_token_refused => "b1-env-blank-token-refused",
        b1_env_missing_url => "b1-env-missing-url",
        b1_env_no_token_no_authorization => "b1-env-no-token-no-authorization",
        b1_env_refused_token => "b1-env-refused-token",
        b1_env_refused_values => "b1-env-refused-values",
        b1_env_token_on_every_call => "b1-env-token-on-every-call",
        b20_a_claim_answered_without_a_token_is_unexpected => "b20-a-claim-answered-without-a-token-is-unexpected",
        b20_a_claiming_follow_sends_a_token_and_keeps_the_one_granted => "b20-a-claiming-follow-sends-a-token-and-keeps-the-one-granted",
        b20_a_reopened_claim_rejoins_with_its_token => "b20-a-reopened-claim-rejoins-with-its-token",
        b20_a_session_follow_reads_every_run => "b20-a-session-follow-reads-every-run",
        b20_a_session_stream_that_ends_reopens => "b20-a-session-stream-that-ends-reopens",
        b20_a_start_sends_the_claims_token => "b20-a-start-sends-the-claims-token",
        b20_session_follow_refusals_by_code_at_open_over_grpc => "b20-session-follow-refusals-by-code-at-open-over-grpc",
        b20_what_a_claim_token_is => "b20-what-a-claim-token-is",
        b21_a_cancelled_run_gives_its_reply => "b21-a-cancelled-run-gives-its-reply",
        b21_a_failed_or_parked_run_gives_its_reply => "b21-a-failed-or-parked-run-gives-its-reply",
        b21_a_refused_start_reads_no_run => "b21-a-refused-start-reads-no-run",
        b21_a_reply_that_cannot_be_read_keeps_the_run => "b21-a-reply-that-cannot-be-read-keeps-the-run",
        b21_a_start_with_no_answer_reads_no_run => "b21-a-start-with-no-answer-reads-no-run",
        b21_an_answered_run_gives_its_reply => "b21-an-answered-run-gives-its-reply",
        b22_a_closing_45s_after_the_open_was_served => "b22-a-closing-45s-after-the-open-was-served",
        b22_a_closing_under_45s_after_the_open_was_not_served => "b22-a-closing-under-45s-after-the-open-was-not-served",
        b22_a_follow_has_no_limit => "b22-a-follow-has-no-limit",
        b22_a_reopened_stream_counts_as_reached => "b22-a-reopened-stream-counts-as-reached",
        b22_a_stream_closed_soon_after_it_opened_was_not_served => "b22-a-stream-closed-soon-after-it-opened-was-not-served",
        b22_every_kind_of_message_counts_as_reached => "b22-every-kind-of-message-counts-as-reached",
        b22_heartbeats_keep_a_long_wait_alive => "b22-heartbeats-keep-a-long-wait-alive",
        b22_silence_past_the_limit_is_unreachable => "b22-silence-past-the-limit-is-unreachable",
        b22_the_program_sets_the_limit => "b22-the-program-sets-the-limit",
        b25_a_run_over_tls_and_http1_with_connect => "b25-a-run-over-tls-and-http1-with-connect",
        b25_a_run_over_tls_and_http1_with_grpc_web => "b25-a-run-over-tls-and-http1-with-grpc-web",
        b25_a_run_over_tls_with_connect => "b25-a-run-over-tls-with-connect",
        b25_a_run_over_tls_with_grpc => "b25-a-run-over-tls-with-grpc",
        b25_a_run_over_tls_with_grpc_web => "b25-a-run-over-tls-with-grpc-web",
        b25_a_server_the_root_store_does_not_trust => "b25-a-server-the-root-store-does-not-trust",
        b25_a_tls_failure_keeps_no_certificate_text => "b25-a-tls-failure-keeps-no-certificate-text",
        b25_grpc_over_http1_loses_a_starts_status => "b25-grpc-over-http1-loses-a-starts-status",
        b2_base_url_refused => "b2-base-url-refused",
        b2_protocol_connect_by_default => "b2-protocol-connect-by-default",
        b2_protocol_grpc => "b2-protocol-grpc",
        b2_protocol_grpc_web => "b2-protocol-grpc-web",
        b3_a_repeated_header_keeps_its_order => "b3-a-repeated-header-keeps-its-order",
        b3_headers_on_every_call => "b3-headers-on-every-call",
        b3_no_token_no_authorization => "b3-no-token-no-authorization",
        b3_reserved_headers => "b3-reserved-headers",
        b4_values_refused => "b4-values-refused",
        b5_labels_on_start => "b5-labels-on-start",
        b5_labels_refused => "b5-labels-refused",
        b6_webhook_delivery => "b6-webhook-delivery",
        b6_webhook_urls => "b6-webhook-urls",
        b6_webhooks_on_start => "b6-webhooks-on-start",
        b7_start_keeps_message_whitespace => "b7-start-keeps-message-whitespace",
        b7_start_named_for_agent => "b7-start-named-for-agent",
        b7_start_refusals => "b7-start-refusals",
        b7_start_refusals_over_grpc => "b7-start-refusals-over-grpc",
        b7_start_request => "b7-start-request",
        b7_start_unreachable => "b7-start-unreachable",
        b8_a_position_the_journal_lacks => "b8-a-position-the-journal-lacks",
        b8_a_read_opens_after_an_earlier_run => "b8-a-read-opens-after-an-earlier-run",
        b8_follow_after_a_position => "b8-follow-after-a-position",
        b8_position_before_reading => "b8-position-before-reading",
        b8_resume_from_a_saved_point => "b8-resume-from-a-saved-point",
        b9_a_follow_that_never_reached_aura_tries_again => "b9-a-follow-that-never-reached-aura-tries-again",
        b9_a_watch_not_found_is_internal => "b9-a-watch-not-found-is-internal",
        b9_a_watch_stream_that_ends_reopens => "b9-a-watch-stream-that-ends-reopens",
        b9_a_watch_whose_first_open_fails_tries_again => "b9-a-watch-whose-first-open-fails-tries-again",
        b9_follow_refusals_by_code => "b9-follow-refusals-by-code",
        b9_follow_refusals_by_code_at_open_over_grpc => "b9-follow-refusals-by-code-at-open-over-grpc",
        b9_follow_refused_at_open => "b9-follow-refused-at-open",
        b9_follow_refused_internal => "b9-follow-refused-internal",
        b9_follow_refused_refused => "b9-follow-refused-refused",
        b9_follow_refused_runnotfound => "b9-follow-refused-runnotfound",
        b9_only_an_item_puts_the_wait_back_to_1s => "b9-only-an-item-puts-the-wait-back-to-1s",
        b9_reopen_after_a_drop => "b9-reopen-after-a-drop",
        b9_run_watch_a_failed_try_adds_no_missed => "b9-run-watch-a-failed-try-adds-no-missed",
        b9_run_watch_a_heartbeat_alone_counts_as_sent => "b9-run-watch-a-heartbeat-alone-counts-as-sent",
        b9_run_watch_a_resync_first_after_a_reopen => "b9-run-watch-a-resync-first-after-a-reopen",
        b9_run_watch_refused => "b9-run-watch-refused",
        b9_run_watch_refused_at_open => "b9-run-watch-refused-at-open",
        b9_run_watch_reopens => "b9-run-watch-reopens",
        b9_run_watch_waits_double_up_to_30s => "b9-run-watch-waits-double-up-to-30s",
        b9_session_watch_internal => "b9-session-watch-internal",
        b9_session_watch_invalid_argument_is_internal => "b9-session-watch-invalid-argument-is-internal",
        b9_session_watch_refused_at_open => "b9-session-watch-refused-at-open",
        b9_session_watch_reopens_from_a_snapshot => "b9-session-watch-reopens-from-a-snapshot",
        b9_session_watch_waits_double_up_to_30s => "b9-session-watch-waits-double-up-to-30s",
        b9_waits_double_up_to_30s => "b9-waits-double-up-to-30s",
    }
    hosted: {
        b36_a_tool_the_host_does_not_serve_is_refused_before_sending => "b36-a-tool-the-host-does-not-serve-is-refused-before-sending",
        b36_an_offer_of_every_hosted_tool_names_each => "b36-an-offer-of-every-hosted-tool-names-each",
        b36_an_offer_of_some_hosted_tools_names_only_those => "b36-an-offer-of-some-hosted-tools-names-only-those",
        b36_rounds_offer_some_hosted_tools => "b36-rounds-offer-some-hosted-tools",
    }
    red: {
    }
}

#[test]
fn every_case_file_has_a_test() {
    let on_disk: BTreeSet<String> = std::fs::read_dir(conformance_dir().join("cases"))
        .expect("the cases directory")
        .map(|entry| entry.expect("a directory entry").path())
        .filter(|path| {
            path.extension()
                .is_some_and(|extension| extension == "json")
        })
        .map(|path| {
            path.file_stem()
                .expect("a file name")
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    let listed: BTreeSet<String> = CASE_NAMES.iter().map(|name| (*name).to_owned()).collect();
    assert_eq!(
        listed.len(),
        CASE_NAMES.len(),
        "a case listed twice, as live and red or twice in one list"
    );
    assert_eq!(
        on_disk, listed,
        "the cases on disk and the cases this runner lists"
    );
}

/// The streams a claim can hold on, as `BEHAVIOUR.md` names them.
const STREAMS: [&str; 4] = ["follow", "session-follow", "session-watch", "run-watch"];

/// The claim ids `BEHAVIOUR.md` defines, with a claim that holds on several
/// streams given once per stream as `B10.1@follow`. Every bullet in a rule
/// is a claim, and a rule's other lines are its table, its `Carried by:`
/// line, or a line ending in `:` that leads into its bullets, so a claim
/// cannot be written without an id.
fn claims_in_behaviour() -> BTreeSet<String> {
    let behaviour = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("BEHAVIOUR.md"),
    )
    .expect("BEHAVIOUR.md");
    let mut claims = BTreeSet::new();
    let mut rule: Option<String> = None;
    let mut claims_in_rule = 0;
    for line in behaviour.lines() {
        if let Some(heading) = line.strip_prefix("## ") {
            rule = heading
                .strip_prefix('B')
                .and_then(|rest| rest.split_once('.'))
                .map(|(number, _)| format!("B{number}"));
            claims_in_rule = 0;
            continue;
        }
        let Some(rule) = &rule else { continue };
        let Some(bullet) = line.strip_prefix("- ") else {
            let lead_in_or_layout = line.is_empty()
                || line.starts_with('#')
                || line.starts_with('|')
                || line.starts_with("Carried by: ")
                || line.ends_with(':');
            assert!(
                lead_in_or_layout,
                "BEHAVIOUR.md, {rule}: a line that is not a claim bullet: {line}"
            );
            continue;
        };
        let (label, _) = bullet
            .split_once(". ")
            .unwrap_or_else(|| panic!("BEHAVIOUR.md, {rule}: a bullet with no claim id: {line}"));
        let (id, streams) = match label.split_once(" [") {
            Some((id, streams)) => (
                id,
                streams
                    .strip_suffix(']')
                    .unwrap_or_else(|| panic!("BEHAVIOUR.md: unclosed stream list: {line}"))
                    .split(", ")
                    .collect(),
            ),
            None => (label, Vec::new()),
        };
        claims_in_rule += 1;
        assert_eq!(
            id,
            format!("{rule}.{claims_in_rule}"),
            "BEHAVIOUR.md: claims in a rule are numbered from 1 in order: {line}"
        );
        assert!(
            streams.len() != 1,
            "BEHAVIOUR.md: a claim on one stream names no stream: {line}"
        );
        for stream in &streams {
            assert!(
                STREAMS.contains(stream),
                "BEHAVIOUR.md: not a stream: `{stream}` in {line}"
            );
        }
        if streams.is_empty() {
            claims.insert(id.to_owned());
        } else {
            claims.extend(streams.iter().map(|stream| format!("{id}@{stream}")));
        }
    }
    claims
}

/// A claim no case can check, and why, from `uncovered.json`.
fn claims_no_case_checks() -> BTreeMap<String, String> {
    serde_json::from_value(read_json(&conformance_dir().join("uncovered.json")))
        .expect("uncovered.json maps claim ids to reasons")
}

#[test]
fn every_claim_has_a_case() {
    let defined = claims_in_behaviour();
    let uncovered = claims_no_case_checks();
    let mut named: BTreeMap<String, Vec<&str>> = BTreeMap::new();
    for name in CASE_NAMES {
        for claim in Case::load(name).rules {
            named.entry(claim).or_default().push(name);
        }
    }
    let mut problems = Vec::new();
    for (claim, cases) in &named {
        if !defined.contains(claim) {
            problems.push(format!(
                "{claim}, named by {cases:?}, is not a claim BEHAVIOUR.md defines"
            ));
        }
        if uncovered.contains_key(claim) {
            problems.push(format!(
                "{claim} is named by {cases:?} and listed in uncovered.json"
            ));
        }
    }
    for (claim, reason) in &uncovered {
        if !defined.contains(claim) {
            problems.push(format!(
                "uncovered.json lists {claim}, which BEHAVIOUR.md does not define"
            ));
        }
        if reason.trim().is_empty() {
            problems.push(format!("uncovered.json gives {claim} no reason"));
        }
    }
    for claim in &defined {
        if !named.contains_key(claim) && !uncovered.contains_key(claim) {
            problems.push(format!("{claim} has no case and is not in uncovered.json"));
        }
    }
    assert!(
        problems.is_empty(),
        "claims and cases:\n{}",
        problems.join("\n")
    );
}

fn reads_back_unchanged<M: DeserializeOwned + Serialize>(file: &str) {
    for (number, frame) in frames_file(file).iter().enumerate() {
        let message: M = serde_json::from_value(frame.clone())
            .unwrap_or_else(|error| panic!("frames/{file} message {number}: {error}"));
        let written = serde_json::to_value(&message).expect("a message writes as JSON");
        assert_eq!(
            frame, &written,
            "frames/{file} message {number} does not read back unchanged"
        );
    }
}

/// The generated types drop a field they do not know, so a misspelled field
/// in a frame would vanish without this.
#[test]
fn frames_read_back_unchanged() {
    let mut checked = 0;
    for entry in std::fs::read_dir(conformance_dir().join("frames")).expect("the frames directory")
    {
        let path = entry.expect("a directory entry").path();
        let file = path
            .file_name()
            .expect("a file name")
            .to_string_lossy()
            .into_owned();
        if file.ends_with("-events.json") {
            reads_back_unchanged::<pb::FollowRunResponse>(&file);
        } else if file == "lifecycle.json" {
            reads_back_unchanged::<pb::WatchSessionsResponse>(&file);
        } else if file.ends_with("-start.json") {
            reads_back_unchanged::<pb::StartRunResponse>(&file);
        } else if file.contains("-cancel") {
            reads_back_unchanged::<pb::CancelRunResponse>(&file);
        } else if file == "runs-listing.json" {
            reads_back_unchanged::<pb::ListRunsResponse>(&file);
        } else {
            panic!("frames/{file}: no message type known for it");
        }
        checked += 1;
    }
    assert!(checked > 0, "no frames were checked");
}
