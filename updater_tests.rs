// Narrow Windows test harness: only updater and update_dialog, not AquaShell
// settings, registry, autostart, desktop, network or live installer entry point.
#![allow(dead_code)]
pub fn log(_: &str) {}
pub fn setting(_: &str) -> Option<String> { None }
pub fn set_setting(_: &str, _: &str) {}
mod notify { pub(crate) fn update_dialog(_: &str, _: &str, _: bool) -> bool { false } }
#[path="src/updater.rs"] mod updater;
