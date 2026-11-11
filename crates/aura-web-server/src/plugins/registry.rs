//! Every plugin compiled into this build. The list is explicit, one line per
//! plugin, since a plugin crate behind a cargo feature needs an explicit
//! reference anyway and an explicit list stays reviewable.

use aura_plugin::Plugin;

pub(crate) fn plugins() -> Vec<Box<dyn Plugin>> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An entry without `id` uses its plugin's name as its id, so every name
    /// has to pass the id rule.
    #[test]
    fn every_plugin_name_is_a_valid_entry_id() {
        for plugin in plugins() {
            assert!(
                aura_config::is_valid_plugin_id(plugin.name()),
                "{}",
                plugin.name()
            );
        }
    }
}
