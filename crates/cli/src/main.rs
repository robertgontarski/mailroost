use std::io::{self, BufRead as _, IsTerminal as _};
use std::process::ExitCode;
use std::sync::{Arc, OnceLock};

use mailroost_cli::{Context, DaemonHost, Exit, Input};
use mailroost_core::secret_store::{Secret, SecretError, SecretKey, SecretStore};

/// The keychain, opened only when the daemon needs a secret, so that no other command ever touches
/// it.
#[derive(Default)]
struct LazyKeychain(OnceLock<Box<dyn SecretStore>>);

impl LazyKeychain {
    fn store(&self) -> Result<&dyn SecretStore, SecretError> {
        if let Some(store) = self.0.get() {
            return Ok(store.as_ref());
        }
        let store = keychain()?;
        Ok(self.0.get_or_init(|| store).as_ref())
    }
}

#[cfg(target_os = "macos")]
fn keychain() -> Result<Box<dyn SecretStore>, SecretError> {
    Ok(Box::new(mailroost_core::secret_store::KeychainStore::new()?))
}

// why: stage 1 keeps secrets in the macOS keychain only, and there is no other place to put them
#[cfg(not(target_os = "macos"))]
fn keychain() -> Result<Box<dyn SecretStore>, SecretError> {
    Err(SecretError::Backend { status: None })
}

impl SecretStore for LazyKeychain {
    fn get(&self, key: &SecretKey) -> Result<Secret, SecretError> {
        self.store()?.get(key)
    }

    fn set(&self, key: &SecretKey, secret: &Secret) -> Result<(), SecretError> {
        self.store()?.set(key, secret)
    }

    fn delete(&self, key: &SecretKey) -> Result<(), SecretError> {
        self.store()?.delete(key)
    }
}

struct StandardInput;

impl Input for StandardInput {
    fn interactive(&self) -> bool {
        io::stdin().is_terminal()
    }

    fn line(&mut self) -> io::Result<String> {
        let mut line = String::new();
        io::stdin().lock().read_line(&mut line)?;
        mailroost_cli::strip_line_end(&mut line);
        Ok(line)
    }

    fn password(&mut self, prompt: &str) -> io::Result<String> {
        if self.interactive() {
            rpassword::prompt_password(prompt)
        } else {
            self.line()
        }
    }
}

fn main() -> ExitCode {
    let Some(home) = std::env::home_dir() else {
        // why: nothing can be done about a closed stderr, and `eprintln!` would panic on it
        let _ = io::Write::write_all(&mut io::stderr(), b"error: there is no home directory\n");
        return Exit::Failure.into();
    };
    let context = Context {
        data_dir: &home.join("Library/Application Support/mailroost"),
        input: &mut StandardInput,
        // why: not locked, as the MCP server writes to it from other threads
        out: &mut io::stdout(),
        err: &mut io::stderr(),
        daemon: Some(DaemonHost {
            home,
            secrets: Arc::new(LazyKeychain::default()),
        }),
    };
    mailroost_cli::run(std::env::args_os(), context).into()
}
