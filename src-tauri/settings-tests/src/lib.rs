// Compile the production preferences and startup code without desktop GUI dependencies.
#[cfg(windows)]
#[allow(dead_code)]
#[path = "../../src/autostart.rs"]
mod autostart;
#[allow(dead_code)]
#[path = "../../src/settings.rs"]
mod settings;
