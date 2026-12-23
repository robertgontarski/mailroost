//! `daemon`: the background program, run here or by `launchd` from a property list in
//! `~/Library/LaunchAgents`.

use std::ffi::{OsStr, OsString};
use std::fs::{self, DirBuilder, Permissions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _, PermissionsExt as _};
use std::path::{self, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use mailroost_daemon::protocol::{
    AccountState, DaemonState, DaemonStatus, HoldReason, Request, Response,
};
use mailroost_daemon::server::{self, Config, Limits, Timings};

use crate::args::DaemonCommand;
use crate::connection::{self, Daemon};
use crate::failure::Failure;
use crate::terminal;
use crate::{Context, DaemonHost, Exit};

/// The name `launchd` knows the daemon by.
const LABEL: &str = "com.mailroost.daemon";
const LAUNCHCTL: &str = "/bin/launchctl";
const PAUSE: Duration = Duration::from_millis(500);
/// How often a stop or a start is looked at again, longer in total than a daemon takes to stop.
const TRIES: u32 = 30;

pub(crate) fn run(context: &mut Context<'_>, command: &DaemonCommand) -> Result<Exit, Failure> {
    if !cfg!(target_os = "macos") {
        return Err(Failure::new(
            Exit::Failure,
            "the background program and its commands are for macOS only",
        ));
    }
    match command {
        DaemonCommand::Install => install(context),
        DaemonCommand::Uninstall => uninstall(context),
        DaemonCommand::Status => status(context),
        DaemonCommand::Run(arguments) => serve(context, arguments.wait),
    }
}

fn host<'a>(context: &'a Context<'_>) -> Result<&'a DaemonHost, Failure> {
    context.daemon.as_ref().ok_or_else(|| {
        Failure::new(
            Exit::Failure,
            "the background program cannot be managed from here",
        )
    })
}

fn serve(context: &mut Context<'_>, wait: bool) -> Result<Exit, Failure> {
    let config = Config {
        data_dir: context.data_dir.to_owned(),
        secrets: Arc::clone(&host(context)?.secrets),
        extra_roots: Vec::new(),
        limits: Limits::default(),
        timings: Timings::default(),
    };
    server::run(config, wait).map_err(|error| Failure::new(Exit::Failure, error.to_string()))?;
    Ok(Exit::Success)
}

fn install(context: &mut Context<'_>) -> Result<Exit, Failure> {
    let home = &host(context)?.home;
    let binary = std::env::current_exe()
        .and_then(path::absolute)
        .map_err(|error| file_failure("find this program", &error))?;
    let content = plist(&binary).map_err(|message| Failure::new(Exit::Failure, message))?;
    let domain = domain(home)?;
    let path = plist_path(home);
    // why: a loaded job keeps the program and the settings it was loaded with
    unload(&domain)?;
    write_plist(&path, &content)?;
    load(&domain, &path)?;
    writeln!(
        context.out,
        "Installed the background program: {}\n\
         It starts now and at every login. macOS may ask whether it may use the keychain; \
         `mailroost daemon status` shows when it waits for that.",
        terminal::line(&binary.to_string_lossy())
    )?;
    Ok(Exit::Success)
}

fn uninstall(context: &mut Context<'_>) -> Result<Exit, Failure> {
    let home = &host(context)?.home;
    unload(&domain(home)?)?;
    let removed = match fs::remove_file(plist_path(home)) {
        Ok(()) => true,
        Err(error) if error.kind() == io::ErrorKind::NotFound => false,
        Err(error) => return Err(file_failure("remove the property list", &error)),
    };
    let message = if removed {
        "Removed the background program. Stored mail and accounts are kept."
    } else {
        "The background program was not installed."
    };
    writeln!(context.out, "{message}")?;
    Ok(Exit::Success)
}

fn file_failure(what: &str, error: &io::Error) -> Failure {
    Failure::new(Exit::Failure, format!("cannot {what}: {}", error.kind()))
}

/// The property list of a daemon that runs `binary`.
fn plist(binary: &Path) -> Result<String, &'static str> {
    let binary = binary
        .to_str()
        .ok_or("the path of this program is not UTF-8, which a property list needs")?;
    if binary.chars().any(char::is_control) {
        return Err("the path of this program has a control character in it");
    }
    let binary = binary
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    // why: no file for the standard streams, which would grow without a limit and be readable by
    // others; the daemon writes its own log
    Ok(format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{LABEL}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{binary}</string>
        <string>daemon</string>
        <string>run</string>
        <string>--wait</string>
    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <true/>
</dict>
</plist>
"#
    ))
}

fn plist_path(home: &Path) -> PathBuf {
    home.join("Library/LaunchAgents")
        .join(format!("{LABEL}.plist"))
}

/// The domain of the graphical session of the user with this id.
fn gui_domain(user: u32) -> String {
    format!("gui/{user}")
}

fn bootstrap_arguments(domain: &str, plist: &Path) -> Vec<OsString> {
    vec!["bootstrap".into(), domain.into(), plist.into()]
}

fn bootout_arguments(domain: &str) -> Vec<OsString> {
    vec!["bootout".into(), format!("{domain}/{LABEL}").into()]
}

fn print_arguments(domain: &str) -> Vec<OsString> {
    vec!["print".into(), format!("{domain}/{LABEL}").into()]
}

fn domain(home: &Path) -> Result<String, Failure> {
    // why: the owner of the home directory gives the user id without `unsafe`
    let owner = fs::metadata(home).map_err(|error| file_failure("read HOME", &error))?;
    Ok(gui_domain(owner.uid()))
}

/// Runs `launchctl` without a shell; returns its exit code, `None` after a signal.
fn launchctl(arguments: &[impl AsRef<OsStr>]) -> Result<Option<i32>, Failure> {
    Command::new(LAUNCHCTL)
        .args(arguments)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|status| status.code())
        .map_err(|error| file_failure("start launchctl", &error))
}

/// Stops the daemon if `launchd` has it, and waits until it is gone.
fn unload(domain: &str) -> Result<(), Failure> {
    if launchctl(&print_arguments(domain))? != Some(0) {
        return Ok(());
    }
    // why: whether it worked shows in whether the job is still there
    launchctl(&bootout_arguments(domain))?;
    for _ in 0..TRIES {
        if launchctl(&print_arguments(domain))? != Some(0) {
            return Ok(());
        }
        thread::sleep(PAUSE);
    }
    Err(Failure::new(
        Exit::Failure,
        "launchd did not stop the running background program",
    ))
}

fn load(domain: &str, plist: &Path) -> Result<(), Failure> {
    let mut tries = 0;
    loop {
        let code = launchctl(&bootstrap_arguments(domain, plist))?;
        if code == Some(0) {
            return Ok(());
        }
        // why: just after a stop `launchd` can still refuse the same name for a moment
        tries += 1;
        if tries == TRIES {
            let code = code.map_or_else(|| "none".to_owned(), |code| code.to_string());
            return Err(Failure::new(
                Exit::Failure,
                format!("launchctl could not start the background program (code {code})"),
            ));
        }
        thread::sleep(PAUSE);
    }
}

fn write_plist(path: &Path, content: &str) -> Result<(), Failure> {
    let failed = |error: io::Error| file_failure("write the property list", &error);
    if let Some(directory) = path.parent() {
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(directory)
            .map_err(failed)?;
    }
    // why: written aside and moved into place, so that `launchd` never reads half a list
    let staged = path.with_extension("tmp");
    fs::write(&staged, content).map_err(failed)?;
    // why: `launchd` refuses a list that others can write
    fs::set_permissions(&staged, Permissions::from_mode(0o644)).map_err(failed)?;
    fs::rename(&staged, path).map_err(failed)
}

fn status(context: &mut Context<'_>) -> Result<Exit, Failure> {
    let Response::Status(status) = Daemon::connect(context)?.call(&Request::Status)? else {
        return Err(connection::unexpected());
    };
    print_status(context.out, &status)?;
    Ok(if matches!(status.state, DaemonState::Failed(_)) {
        Exit::Database
    } else {
        Exit::Success
    })
}

fn print_status(out: &mut dyn Write, status: &DaemonStatus) -> io::Result<()> {
    let version = terminal::line(&status.version);
    match &status.state {
        DaemonState::Ready => writeln!(out, "Running (version {version}).")?,
        DaemonState::WaitingForKeychain => writeln!(
            out,
            "Running (version {version}), waiting for the keychain. macOS is most likely asking \
             whether Mailroost may use it: answer that dialog."
        )?,
        DaemonState::Failed(failure) => writeln!(
            out,
            "Running (version {version}), but it cannot use the database: {}",
            terminal::line(&failure.message)
        )?,
    }
    for account in &status.accounts {
        let state = match &account.state {
            AccountState::AwaitingFirstSync => "waiting for the first `mailroost sync`".to_owned(),
            AccountState::Watching => "up to date, waiting for new mail".to_owned(),
            AccountState::Synchronizing => "synchronizing".to_owned(),
            AccountState::Retrying(failure) => format!(
                "the last attempt failed and another follows: {}",
                failure.message
            ),
            AccountState::PasswordRefused => {
                "the server refused the password; nothing more is tried until `mailroost sync`"
                    .to_owned()
            }
        };
        let info = &account.account;
        writeln!(
            out,
            "Account {}, {} on {}: {}",
            info.number(),
            terminal::line(&info.login),
            terminal::line(&info.host),
            terminal::line(&state)
        )?;
        for held in &account.held {
            let why = match held.reason {
                HoldReason::EmptyList => "the server listed nothing; check the mailbox there",
                HoldReason::TooMany => "too many to remove without your consent",
                HoldReason::IncompleteList => "the server's list was incomplete",
                HoldReason::DownloadPending => "messages that may replace them are still waiting",
                HoldReason::DownloadFailed => "some replacements could not be downloaded",
            };
            writeln!(
                out,
                "  removal held back in {} (messages kept: {}): {why}",
                terminal::line(&held.folder),
                held.messages
            )?;
        }
        if account.held.iter().any(|held| held.reason.can_be_allowed()) {
            writeln!(
                out,
                "  to delete the local copies for good: `mailroost sync --account {} \
                 --allow-mass-delete`, which applies to every folder of this account",
                info.number()
            )?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use mailroost_daemon::protocol::{AccessLevel, AccountInfo, AccountKind, AccountStatus, Held};

    use super::*;

    const SPACED: &str = "/Users/Jan Kowalski/R&D <tools>/mailroost";

    #[test]
    fn the_property_list_starts_the_daemon_at_login_and_keeps_it_running() {
        let list = plist(Path::new("/opt/bin/mailroost")).expect("a list");

        for expected in [
            "<key>Label</key>\n    <string>com.mailroost.daemon</string>",
            "<string>/opt/bin/mailroost</string>\n        <string>daemon</string>\n        \
             <string>run</string>\n        <string>--wait</string>",
            "<key>RunAtLoad</key>\n    <true/>",
            "<key>KeepAlive</key>\n    <true/>",
        ] {
            assert!(list.contains(expected), "{expected}: {list}");
        }
    }

    #[test]
    fn a_path_with_spaces_and_markup_stays_one_escaped_string_in_the_property_list() {
        let list = plist(Path::new(SPACED)).expect("a list");

        let expected = "<string>/Users/Jan Kowalski/R&amp;D &lt;tools&gt;/mailroost</string>";
        assert!(list.contains(expected), "{list}");
    }

    #[test]
    fn a_path_with_a_control_character_gets_no_property_list() {
        assert!(plist(Path::new("/opt/bin\n/mailroost")).is_err());
    }

    #[test]
    fn launchctl_gets_each_path_as_one_argument() {
        let path = plist_path(Path::new("/Users/Jan Kowalski"));

        let arguments = bootstrap_arguments(&gui_domain(501), &path);

        assert_eq!(
            arguments,
            [
                "bootstrap",
                "gui/501",
                "/Users/Jan Kowalski/Library/LaunchAgents/com.mailroost.daemon.plist"
            ]
        );
        assert_eq!(
            bootout_arguments("gui/501"),
            ["bootout", "gui/501/com.mailroost.daemon"]
        );
        assert_eq!(
            print_arguments("gui/501"),
            ["print", "gui/501/com.mailroost.daemon"]
        );
    }

    #[test]
    fn status_says_that_the_daemon_waits_for_the_keychain() {
        let status = DaemonStatus {
            version: "0.1.0".to_owned(),
            state: DaemonState::WaitingForKeychain,
            accounts: vec![AccountStatus {
                account: AccountInfo {
                    id: Some(1),
                    kind: AccountKind::Imap,
                    host: "imap.example.test".to_owned(),
                    port: std::num::NonZeroU16::MIN,
                    login: "user".to_owned(),
                    agent_access: false,
                    agent_level: AccessLevel::Off,
                    agent_organize: false,
                },
                state: AccountState::Watching,
                held: Vec::new(),
            }],
        };
        let mut out = Vec::new();

        print_status(&mut out, &status).expect("written");

        let out = String::from_utf8(out).expect("UTF-8");
        assert!(out.contains("waiting for the keychain"), "{out}");
        assert!(
            out.contains("Account 1, user on imap.example.test"),
            "{out}"
        );
    }

    #[test]
    fn status_names_the_account_in_the_command_that_allows_a_held_removal() {
        let status = DaemonStatus {
            version: "0.1.0".to_owned(),
            state: DaemonState::Ready,
            accounts: vec![AccountStatus {
                account: AccountInfo {
                    id: Some(7),
                    kind: AccountKind::Imap,
                    host: "imap.example.test".to_owned(),
                    port: std::num::NonZeroU16::MIN,
                    login: "user".to_owned(),
                    agent_access: false,
                    agent_level: AccessLevel::Off,
                    agent_organize: false,
                },
                state: AccountState::Watching,
                held: vec![Held {
                    folder: "INBOX".to_owned(),
                    messages: 10,
                    reason: HoldReason::TooMany,
                }],
            }],
        };
        let mut out = Vec::new();

        print_status(&mut out, &status).expect("written");

        let out = String::from_utf8(out).expect("UTF-8");
        assert!(
            out.contains(
                "`mailroost sync --account 7 --allow-mass-delete`, which applies to every folder \
                 of this account"
            ),
            "{out}"
        );
    }
}
