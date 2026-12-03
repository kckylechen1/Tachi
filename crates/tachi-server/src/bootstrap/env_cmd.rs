mod bindings;
mod command;
mod dotenv_lines;
mod edit;
mod materialize;
mod shell;
mod types;

pub(super) use bindings::build_project_env_plan;
pub(super) use command::run_env_command;
pub(super) use dotenv_lines::{assignment_rhs, DotenvText};
#[cfg(test)]
pub(crate) use materialize::run_with_project_env;
pub(crate) use materialize::{spawn_project_command, wait_for_project_command};

#[cfg(test)]
mod tests;
