pub(crate) mod actions;
#[cfg(windows)]
pub(crate) mod close_prompt;
pub(crate) mod main_window;
pub(crate) mod startup_loading;
#[cfg(any(windows, test))]
mod windows_placement;
