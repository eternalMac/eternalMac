pub const SESSION_LIST_BEGIN_MARKER: &str = "__ETERNALMAC_SESSIONS_BEGIN__";
pub const SESSION_LIST_END_MARKER: &str = "__ETERNALMAC_SESSIONS_END__";
pub const SESSION_LIST_STATUS_MARKER: &str = "__ETERNALMAC_SESSIONS_STATUS__:";
pub const SESSION_RECONCILE_STATUS_MARKER: &str = "__ETERNALMAC_RECONCILE_STATUS__:";
pub const SESSION_CREATE_STATUS_MARKER: &str = "__ETERNALMAC_CREATE_STATUS__:";
pub const REACHABILITY_PROBE_COMMAND: &str = "printf '__ETERNALMAC_PROBE_STATUS__:0\\n'";
pub const REACHABILITY_STATUS_MARKER: &str = "__ETERNALMAC_PROBE_STATUS__:";

pub fn require_remote_success(stdout: &str, marker: &str) -> Result<()> {
    let statuses = stdout
        .lines()
        .filter_map(|line| line.trim().strip_prefix(marker))
        .collect::<Vec<_>>();
    if statuses != ["0"] {
        bail!("remote command did not acknowledge success (missing, failed, or ambiguous result)");
    }
    Ok(())
}

pub fn build_ensure_sessions_args_with_options(
    server: &str,
    server_ssh_user: Option<&str>,
    server_etterminal_path: Option<&str>,
    sessions: &[String],
) -> Vec<String> {
    let mut commands = Vec::new();
    for session in sessions {
        let target = quote_shell_arg(&format!("={session}"));
        let name = quote_shell_arg(session);
        // The second check tolerates another client creating the same pin.
        commands.push(format!("(tmux has-session -t {target} 2>/dev/null || tmux new-session -d -s {name} || tmux has-session -t {target})"));
    }
    let command = format!("{}; result=$?; printf '{SESSION_RECONCILE_STATUS_MARKER}%s\\n' \"$result\"; exit \"$result\"", if commands.is_empty() { "true".into() } else { commands.join(" && ") });
    build_remote_command_args_with_options(
        server,
        server_ssh_user,
        server_etterminal_path,
        &command,
    )
}

fn quote_shell_arg(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

pub fn build_remote_command_args(server: &str, command: &str) -> Vec<String> {
    build_remote_command_args_with_options(server, None, None, command)
}

pub fn build_remote_command_args_with_options(
    server: &str,
    _server_ssh_user: Option<&str>,
    server_etterminal_path: Option<&str>,
    command: &str,
) -> Vec<String> {
    // ET reads the managed SSH config for the server user; keep the host argument stable.
    let mut args = Vec::new();
    if let Some(path) = server_etterminal_path.filter(|path| !path.trim().is_empty()) {
        args.push("--terminal-path".into());
        // ET inserts this option directly into its remote SSH shell command.
        args.push(quote_shell_arg(path));
    }
    // ET 7 treats arguments after the host as command words and gives -c its
    // OpenSSH meaning. This ordering and long option also work with ET 6.
    args.extend(["--command".into(), command.to_string(), server.to_string()]);
    args
}

pub fn build_attach_args(server: &str, session: &str) -> Vec<String> {
    build_attach_args_with_options(server, None, None, session)
}

pub fn build_attach_args_with_options(
    server: &str,
    server_ssh_user: Option<&str>,
    server_etterminal_path: Option<&str>,
    session: &str,
) -> Vec<String> {
    build_remote_command_args_with_options(
        server,
        server_ssh_user,
        server_etterminal_path,
        &format!("tmux attach -t {}", quote_shell_arg(&format!("={session}"))),
    )
}

pub fn build_list_sessions_args(server: &str) -> Vec<String> {
    build_list_sessions_args_with_options(server, None, None)
}

pub fn build_list_sessions_args_with_options(
    server: &str,
    server_ssh_user: Option<&str>,
    server_etterminal_path: Option<&str>,
) -> Vec<String> {
    let command = format!(
        "printf '{}\\n'; tmux list-sessions -F 'session:#S'; result=$?; printf '{}%s\\n' \"$result\"; printf '{}\\n'; exit \"$result\"",
        SESSION_LIST_BEGIN_MARKER, SESSION_LIST_STATUS_MARKER, SESSION_LIST_END_MARKER
    );
    build_remote_command_args_with_options(
        server,
        server_ssh_user,
        server_etterminal_path,
        &command,
    )
}

pub fn build_new_session_args(server: &str, session: &str) -> Vec<String> {
    build_new_session_args_with_options(server, None, None, session)
}

pub fn build_new_session_args_with_options(
    server: &str,
    server_ssh_user: Option<&str>,
    server_etterminal_path: Option<&str>,
    session: &str,
) -> Vec<String> {
    build_remote_command_args_with_options(
        server,
        server_ssh_user,
        server_etterminal_path,
        &format!("tmux new-session -d -s {}; result=$?; printf '{SESSION_CREATE_STATUS_MARKER}%s\\n' \"$result\"; exit \"$result\"", quote_shell_arg(session)),
    )
}
use anyhow::{bail, Result};
