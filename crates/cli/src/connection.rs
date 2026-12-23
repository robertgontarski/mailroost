//! The connection to the background program, which alone holds the database, the passwords and the
//! connections to the mail servers.

use mailroost_daemon::client::Client;
use mailroost_daemon::protocol::{Request, Response, Role, socket_path};
use tokio::runtime::Runtime;

use crate::failure::Failure;
use crate::{Context, Exit};

/// One connection. Dropping it cancels the request that is running, as an interrupted command does.
pub(crate) struct Daemon {
    // why: declared first, as the socket belongs to the runtime and has to go before it
    client: Client,
    runtime: Runtime,
}

impl Daemon {
    pub(crate) fn connect(context: &Context<'_>) -> Result<Self, Failure> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| {
                Failure::new(Exit::Failure, format!("cannot start: {}", error.kind()))
            })?;
        let socket = socket_path(context.data_dir);
        let client = runtime.block_on(Client::connect(&socket, Role::User))?;
        Ok(Self { client, runtime })
    }

    pub(crate) fn send(&mut self, request: &Request) -> Result<(), Failure> {
        Ok(self.runtime.block_on(self.client.send(request))?)
    }

    /// The next response; a request that failed as a whole comes back as the error.
    pub(crate) fn receive(&mut self) -> Result<Response, Failure> {
        Ok(self.runtime.block_on(self.client.receive())?)
    }

    /// For a request with a single answer.
    pub(crate) fn call(&mut self, request: &Request) -> Result<Response, Failure> {
        self.send(request)?;
        self.receive()
    }
}

/// An answer that does not belong to the request.
pub(crate) fn unexpected() -> Failure {
    Failure::new(Exit::Failure, "the daemon gave an unexpected answer")
}
