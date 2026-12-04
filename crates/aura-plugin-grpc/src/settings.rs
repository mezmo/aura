use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use aura_plugin::PluginError;
use aura_plugin_proto::{HOST_SOCKET_ENV, LIFELINE_ENV, PLUGIN_SOCKET_ENV};
use serde::Deserialize;

pub(crate) const HOST_SOCKET: &str = "host.sock";

pub(crate) const PLUGIN_SOCKET: &str = "plugin.sock";

/// Below macOS's 104 bytes with its NUL.
pub(crate) const MAX_SOCKET_PATH: usize = 100;

/// An entry's settings, read whole and then checked as one.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Raw {
    #[serde(default)]
    command: Option<Command>,
    #[serde(default)]
    connect: Option<SocketDir>,
    #[serde(default)]
    env: Option<Env>,
    #[serde(default)]
    config: serde_json::Map<String, serde_json::Value>,
}

#[derive(Debug, Deserialize)]
#[serde(try_from = "Raw")]
pub(crate) struct Settings {
    pub(crate) mode: Mode,
    pub(crate) config: serde_json::Map<String, serde_json::Value>,
}

/// How the host reaches the entry's process.
#[derive(Debug)]
pub(crate) enum Mode {
    /// The host starts the process, and stops and restarts it.
    Launch(LaunchSettings),
    /// Something else, such as the kubelet, runs the process, which serves
    /// `plugin.sock` in this directory.
    Connect(SocketDir),
}

#[derive(Debug)]
pub(crate) struct LaunchSettings {
    pub(crate) command: Command,
    pub(crate) env: Env,
}

impl TryFrom<Raw> for Settings {
    type Error = String;

    fn try_from(raw: Raw) -> Result<Self, String> {
        let mode = match (raw.command, raw.connect) {
            (Some(command), None) => Mode::Launch(LaunchSettings {
                command,
                env: raw.env.unwrap_or_default(),
            }),
            (None, Some(dir)) => {
                if raw.env.is_some() {
                    return Err(
                        "`env` cannot apply to an entry that sets `connect`, since the host does \
                         not start its process"
                            .to_owned(),
                    );
                }
                Mode::Connect(dir)
            }
            (Some(_), Some(_)) => {
                return Err("set one of `command` and `connect`, not both".to_owned());
            }
            (None, None) => {
                return Err(
                    "set `command` to start the plugin, or `connect` to reach one that runs \
                     beside the server"
                        .to_owned(),
                );
            }
        };
        Ok(Self {
            mode,
            config: raw.config,
        })
    }
}

impl Settings {
    pub(crate) fn parse(settings: &serde_json::Value) -> Result<Self, PluginError> {
        serde_json::from_value(settings.clone())
            .map_err(|error| PluginError::new(format!("invalid grpc settings: {error}")))
    }
}

/// An absolute directory whose sockets' paths fit `MAX_SOCKET_PATH`.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(try_from = "String")]
pub(crate) struct SocketDir(PathBuf);

impl TryFrom<String> for SocketDir {
    type Error = String;

    fn try_from(dir: String) -> Result<Self, String> {
        let path = PathBuf::from(&dir);
        if dir.contains('\0') || !path.is_absolute() {
            return Err(format!("`connect` must be an absolute path, not `{dir}`"));
        }
        if path.join(PLUGIN_SOCKET).as_os_str().len() > MAX_SOCKET_PATH {
            return Err(format!(
                "`connect` is too long for a socket path: {PLUGIN_SOCKET} in it must fit in \
                 {MAX_SOCKET_PATH} bytes"
            ));
        }
        Ok(Self(path))
    }
}

impl SocketDir {
    pub(crate) fn path(&self) -> &Path {
        &self.0
    }
}

/// A path, never a bare name.
#[derive(Clone, Debug, Deserialize)]
#[serde(try_from = "String")]
pub(crate) struct Command(PathBuf);

impl TryFrom<String> for Command {
    type Error = String;

    fn try_from(command: String) -> Result<Self, String> {
        let path = PathBuf::from(&command);
        if command.is_empty() || command.contains('\0') {
            return Err("`command` must name an executable".to_owned());
        }
        if !path.is_absolute() && path.components().count() < 2 {
            return Err(format!(
                "`command` must be a path to an executable, such as `./{command}`, not a bare \
                 name"
            ));
        }
        Ok(Self(path))
    }
}

impl Command {
    pub(crate) fn path(&self) -> &Path {
        &self.0
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(try_from = "BTreeMap<String, String>")]
pub(crate) struct Env(BTreeMap<String, String>);

impl TryFrom<BTreeMap<String, String>> for Env {
    type Error = String;

    fn try_from(env: BTreeMap<String, String>) -> Result<Self, String> {
        for (name, value) in &env {
            if name.is_empty() || name.contains(['=', '\0']) {
                return Err(format!("`{name}` cannot name an environment variable"));
            }
            if [HOST_SOCKET_ENV, PLUGIN_SOCKET_ENV, LIFELINE_ENV].contains(&name.as_str()) {
                return Err(format!("`{name}` is the host's to set"));
            }
            if value.contains('\0') {
                return Err(format!("the value of `{name}` holds a NUL byte"));
            }
        }
        Ok(Self(env))
    }
}

impl Env {
    pub(crate) fn iter(&self) -> impl Iterator<Item = (&String, &String)> {
        self.0.iter()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn launch(settings: &Settings) -> &LaunchSettings {
        match &settings.mode {
            Mode::Launch(launch) => launch,
            Mode::Connect(_) => panic!("the entry launches its process"),
        }
    }

    #[test]
    fn settings_take_defaults() {
        let settings = Settings::parse(&serde_json::json!({"command": "/bin/bot"})).unwrap();

        let launched = launch(&settings);
        assert_eq!(launched.command.path(), Path::new("/bin/bot"));
        assert_eq!(launched.env.iter().count(), 0);
        assert!(settings.config.is_empty());
    }

    #[test]
    fn settings_carry_what_the_entry_sets() {
        let settings = Settings::parse(&serde_json::json!({
            "command": "./bot",
            "env": {"BOT_TOKEN": "t", "PATH": "/opt/bin"},
            "config": {"team": "a"},
        }))
        .unwrap();

        let launched = launch(&settings);
        assert_eq!(launched.command.path(), Path::new("./bot"));
        let env: Vec<_> = launched.env.iter().collect();
        assert_eq!(
            env,
            [
                (&"BOT_TOKEN".to_owned(), &"t".to_owned()),
                (&"PATH".to_owned(), &"/opt/bin".to_owned())
            ]
        );
        assert_eq!(settings.config["team"], "a");
    }

    #[test]
    fn a_connect_entry_names_its_socket_directory() {
        let settings = Settings::parse(&serde_json::json!({
            "connect": "/var/run/aura/bot",
            "config": {"team": "a"},
        }))
        .unwrap();

        let Mode::Connect(dir) = &settings.mode else {
            panic!("the entry connects");
        };
        assert_eq!(dir.path(), Path::new("/var/run/aura/bot"));
        assert_eq!(settings.config["team"], "a");
    }

    #[test]
    fn settings_refuse_what_cannot_run() {
        let long = format!("/{}", "d".repeat(MAX_SOCKET_PATH));
        for bad in [
            serde_json::json!({}),
            serde_json::json!({"command": ""}),
            serde_json::json!({"command": "bot"}),
            serde_json::json!({"command": "a\u{0}b"}),
            serde_json::json!({"command": "/bot", "env": {"": "x"}}),
            serde_json::json!({"command": "/bot", "env": {"A=B": "x"}}),
            serde_json::json!({"command": "/bot", "env": {"A": "x\u{0}"}}),
            serde_json::json!({"command": "/bot", "env": {"A": 1}}),
            serde_json::json!({"command": "/bot", "env": {HOST_SOCKET_ENV: "/x"}}),
            serde_json::json!({"command": "/bot", "env": {PLUGIN_SOCKET_ENV: "/x"}}),
            serde_json::json!({"command": "/bot", "env": {LIFELINE_ENV: "stdin"}}),
            serde_json::json!({"command": "/bot", "config": "x"}),
            serde_json::json!({"command": "/bot", "image": "acme/bot"}),
            serde_json::json!({"command": "/bot", "args": ["x"]}),
            serde_json::json!({"command": "/bot", "name": "acme.bot"}),
            serde_json::json!({"command": "/bot", "answer_slots": 4}),
            serde_json::json!({"command": "/bot", "stop_grace_secs": 3}),
            serde_json::json!({"command": "/bot", "max_restart_backoff_secs": 5}),
            serde_json::json!({"command": "/bot", "connect": "/run/bot"}),
            serde_json::json!({"connect": ""}),
            serde_json::json!({"connect": "run/bot"}),
            serde_json::json!({"connect": "/run/\u{0}"}),
            serde_json::json!({"connect": long}),
            serde_json::json!({"connect": 7}),
            serde_json::json!({"connect": "/run/bot", "env": {}}),
        ] {
            assert!(Settings::parse(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_refused_setting_names_itself() {
        let refused =
            |settings: serde_json::Value| Settings::parse(&settings).unwrap_err().to_string();

        let bare = refused(serde_json::json!({"command": "bot"}));
        assert!(bare.contains("not a bare name"), "{bare}");
        let both = refused(serde_json::json!({"command": "/bot", "connect": "/run/bot"}));
        assert!(both.contains("not both"), "{both}");
        let neither = refused(serde_json::json!({}));
        assert!(neither.contains("set `command`"), "{neither}");
        let env = refused(serde_json::json!({"connect": "/run/bot", "env": {}}));
        assert!(
            env.contains("`env` cannot apply to an entry that sets `connect`"),
            "{env}"
        );
        let relative = refused(serde_json::json!({"connect": "run/bot"}));
        assert!(relative.contains("absolute path"), "{relative}");
    }
}
