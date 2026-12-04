//! `arah-plugins`: Composable built-in & third-party plugins for `arah-agent`.
#![recursion_limit = "256"]

pub mod arah_plugin;
pub mod core_builtins;
pub mod demotic_plugin;
pub mod external;
pub mod synergy_plugin;

pub use arah_plugin::{ArahPlugin, ArahServiceHandle, scan_donor_vendoring};
pub use core_builtins::{CoreBuiltinsPlugin, CoreServices, ProviderFactory};
pub use demotic_plugin::{DemoticPlugin, DemoticServiceHandle, scan_handrolled_demotic};
pub use external::{ExternalPlugin, ExternalPluginConfig, discover_external_plugins};
pub use synergy_plugin::SynergyPlugin;
