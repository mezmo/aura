//! The handshake sends `HostInfo` in `PluginServiceNameRequest` and reads
//! `PluginServiceNameResponse` back. `spec/process.md`'s Handshake holds the
//! rules.

use std::collections::BTreeSet;

use aura_plugin::InstanceName;
use aura_plugin_proto::v1::{
    self, HostInfo, PluginServiceNameResponse, answerer_service_server, background_service_server,
    bus_service_server, host_service_server, http_handler_service_server, inbox_service_server,
    kv_service_server, log_service_server, plugin_service_server, records_service_server,
    runs_service_server, tools_service_server,
};

const MAX_VERSION_LEN: usize = 128;

const PLUGIN_SERVICES: [&str; 5] = [
    plugin_service_server::SERVICE_NAME,
    tools_service_server::SERVICE_NAME,
    http_handler_service_server::SERVICE_NAME,
    background_service_server::SERVICE_NAME,
    answerer_service_server::SERVICE_NAME,
];

const HOST_SERVICES: [&str; 7] = [
    host_service_server::SERVICE_NAME,
    log_service_server::SERVICE_NAME,
    kv_service_server::SERVICE_NAME,
    records_service_server::SERVICE_NAME,
    bus_service_server::SERVICE_NAME,
    runs_service_server::SERVICE_NAME,
    inbox_service_server::SERVICE_NAME,
];

pub(crate) fn host_info() -> HostInfo {
    HostInfo {
        revision: v1::REVISION,
        serves: HOST_SERVICES.map(str::to_owned).into(),
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Declared {
    pub(crate) name: InstanceName,
    pub(crate) version: String,
    /// The plugin's revision, which the host writes at.
    pub(crate) revision: u32,
    serves: BTreeSet<String>,
}

impl Declared {
    /// Reads a plugin's `PluginServiceNameResponse` under `name`, refusing what
    /// `spec/process.md`'s Handshake refuses.
    pub(crate) fn read(
        named: PluginServiceNameResponse,
        name: InstanceName,
    ) -> Result<Self, String> {
        let version_fits = named.version.len() <= MAX_VERSION_LEN
            && named
                .version
                .bytes()
                .all(|byte| (0x20..=0x7e).contains(&byte));
        if !version_fits {
            return Err(format!(
                "the plugin's version is not up to {MAX_VERSION_LEN} printable ASCII characters"
            ));
        }
        if named.revision == 0 || named.revision > v1::REVISION {
            return Err(format!(
                "the plugin speaks revision {} of {}, and this host speaks revision {}; upgrade \
                 Aura or build the plugin against an older SDK",
                named.revision,
                v1::PACKAGE,
                v1::REVISION
            ));
        }
        if let Some(unknown) = named
            .serves
            .iter()
            .find(|service| !PLUGIN_SERVICES.contains(&service.as_str()))
        {
            return Err(format!(
                "the plugin serves {unknown}, which revision {} of {} does not name",
                named.revision,
                v1::PACKAGE
            ));
        }
        Ok(Self {
            name,
            version: named.version,
            revision: named.revision,
            serves: named.serves.into_iter().collect(),
        })
    }

    pub(crate) fn serves(&self, service: &str) -> bool {
        self.serves.contains(service)
    }

    /// What a restarted process declares that differs from the first process's
    /// declaration. The name holds the executable's digest, and the version is
    /// only a label.
    pub(crate) fn differs(&self, later: &Self) -> Option<&'static str> {
        if self.name != later.name {
            Some("name")
        } else if self.revision != later.revision {
            Some("revision")
        } else if self.serves != later.serves {
            Some("service list")
        } else {
            None
        }
    }

    /// [`differs`](Self::differs) for a process the host connects to, whose
    /// version stands for its executable.
    pub(crate) fn differs_in_version(&self, later: &Self) -> Option<&'static str> {
        if self.version == later.version {
            self.differs(later)
        } else {
            Some("version")
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn named(serves: &[&str]) -> PluginServiceNameResponse {
        PluginServiceNameResponse {
            name: "acme.bot".to_owned(),
            version: "1.4.2".to_owned(),
            revision: 1,
            serves: serves.iter().map(|service| (*service).to_owned()).collect(),
        }
    }

    fn read(named: PluginServiceNameResponse) -> Result<Declared, String> {
        let name = InstanceName::new("acme.bot", "sha256:test").unwrap();
        Declared::read(named, name)
    }

    pub(crate) fn declared(serves: &[&str]) -> Declared {
        read(named(serves)).unwrap()
    }

    #[test]
    fn the_host_lists_every_service_it_has() {
        let info = host_info();
        assert_eq!(info.revision, v1::REVISION);
        assert_eq!(info.serves, HOST_SERVICES);
    }

    #[test]
    fn a_revision_of_0_or_above_the_hosts_is_refused_naming_both() {
        for revision in [0, v1::REVISION + 1] {
            let mut newer = named(&[]);
            newer.revision = revision;
            let error = read(newer).unwrap_err();
            assert!(
                error.contains(&format!("revision {revision}"))
                    && error.contains(&format!("revision {}", v1::REVISION))
                    && error.contains("upgrade Aura"),
                "{error}"
            );
        }
        assert_eq!(read(named(&[])).unwrap().revision, v1::REVISION);
    }

    #[test]
    fn a_name_response_outside_the_rules_fails() {
        for version in ["x".repeat(MAX_VERSION_LEN + 1), "1.0\n".to_owned()] {
            let mut bad = named(&[]);
            bad.version = version;
            assert!(read(bad).unwrap_err().contains("version"));
        }
        let mut longest = named(&[]);
        longest.version = "v".repeat(MAX_VERSION_LEN);
        assert!(read(longest).is_ok());

        for unknown in [
            "aura.plugin.v1.StreamingToolsService",
            runs_service_server::SERVICE_NAME,
            "aura.plugin.testing.v1.OverridesService",
        ] {
            let error = read(named(&[unknown])).unwrap_err();
            assert!(error.contains("does not name"), "{error}");
        }
    }

    #[test]
    fn a_restart_compares_its_build_but_not_its_version() {
        let first = declared(&[
            tools_service_server::SERVICE_NAME,
            answerer_service_server::SERVICE_NAME,
        ]);
        let mut reordered = named(&[
            answerer_service_server::SERVICE_NAME,
            tools_service_server::SERVICE_NAME,
        ]);
        reordered.version = "1.4.3".to_owned();
        assert_eq!(first.differs(&read(reordered).unwrap()), None);

        let fewer = declared(&[tools_service_server::SERVICE_NAME]);
        assert_eq!(first.differs(&fewer), Some("service list"));
    }
}
