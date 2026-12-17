pub mod agent_overview;
pub mod markdown;
pub mod pre_launch;
pub mod prompt;
pub mod status_line;
pub mod welcome;

// Sub-modules extracted from the original prompt.rs
pub(crate) mod animation;
pub(crate) mod conversation_view;
pub(crate) mod event_replay;
pub(crate) mod input_frame;
pub(crate) mod input_hint;
pub(crate) mod mid_stream;
pub(crate) mod orchestrator;
pub(crate) mod prompt_handoff;
pub(crate) mod quiet_output;
pub(crate) mod session_list;
pub(crate) mod session_notes;
pub(crate) mod session_watch;
pub(crate) mod state;
pub(crate) mod status_bar;
pub(crate) mod stream_panel;
pub(crate) mod terminal_status;
pub(crate) mod text;
pub(crate) mod wrap;
