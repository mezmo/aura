pub mod agent_config;
pub mod api;
pub mod aura_dir;
pub mod backend;
pub mod chat_path;
pub mod cli;
pub mod config;
pub mod event_names;
#[cfg(feature = "standalone-cli")]
pub mod governance;
pub mod init;
pub mod logging;
pub mod oneshot;
pub mod permissions;
pub mod repl;
pub mod theme;
pub mod tools;
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    reason = "terminal rows, columns and colour channels: float casts saturate \
              and every row count fits a terminal"
)]
pub mod ui;
#[cfg(feature = "webserver")]
pub mod webserver;

#[cfg(test)]
pub(crate) mod test_fixtures;
