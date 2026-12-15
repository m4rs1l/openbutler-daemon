//! The settings arms over dispatch: reload, setup, and the four
//! `settings.set-*` writers, each audited under `audit.settings_changed`.

mod agent_computer;
mod backup_schedule;
mod listen;
mod policy;
mod reload;
mod setup;
mod trusted_paths;
mod update_settings;

pub(super) use agent_computer::agent_computer;
pub(super) use backup_schedule::backup_schedule;
pub(super) use listen::listen;
pub(super) use policy::policy;
pub(super) use reload::reload;
pub(super) use setup::{models, setup, setup_review};
pub(super) use trusted_paths::trusted_paths;
pub(super) use update_settings::update;
