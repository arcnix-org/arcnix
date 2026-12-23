mod local_terminal;
pub(crate) mod octoscode_ui;
pub(crate) use local_terminal::check_support as check_local_terminal;
pub(crate) mod terminal;
pub(crate) mod terminal_agent;
pub(crate) mod terminal_assistant;
pub(crate) mod terminal_colors;
pub(crate) mod terminal_commands;
pub(crate) mod terminal_menu;
pub(crate) mod terminal_worker;
#[cfg(test)]
pub(crate) mod terminal_worker_tests;
