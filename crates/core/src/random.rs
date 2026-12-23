use std::fs::File;
use std::io::{self, Read as _};

/// Fills `bytes` from the random generator of the system.
pub fn fill(bytes: &mut [u8]) -> Result<(), io::ErrorKind> {
    // why: the system generator, read with the standard library because no random crate is approved
    File::open("/dev/urandom")
        .and_then(|mut source| source.read_exact(bytes))
        .map_err(|error| error.kind())
}
