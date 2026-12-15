//! Standard output sent nowhere for a while, so the CLI can read a session's
//! runs through the same rendering it uses live and draw the result once.

use std::io::Write;

/// Standard output sent to `/dev/null` while this is held.
pub struct QuietOutput {
    #[cfg(unix)]
    saved_stdout: libc::c_int,
}

impl QuietOutput {
    /// Sends standard output to `/dev/null`. `None` when it cannot, in which
    /// case the output goes on to the terminal.
    #[cfg(unix)]
    pub fn begin() -> Option<Self> {
        let _ = std::io::stdout().flush();
        let null = std::fs::OpenOptions::new()
            .write(true)
            .open("/dev/null")
            .ok()?;
        // SAFETY: plain descriptor calls on standard output and a file this
        // function opened. `dup` gives a new descriptor or -1, and `dup2`
        // only replaces standard output.
        unsafe {
            let saved_stdout = libc::dup(libc::STDOUT_FILENO);
            if saved_stdout < 0 {
                return None;
            }
            if libc::dup2(std::os::fd::AsRawFd::as_raw_fd(&null), libc::STDOUT_FILENO) < 0 {
                libc::close(saved_stdout);
                return None;
            }
            Some(Self { saved_stdout })
        }
    }

    /// Standard output can be sent to `/dev/null` on Unix only, so this
    /// gives `None` and the output goes on to the terminal.
    #[cfg(not(unix))]
    pub fn begin() -> Option<Self> {
        None
    }
}

impl Drop for QuietOutput {
    fn drop(&mut self) {
        let _ = std::io::stdout().flush();
        // SAFETY: puts back the descriptor `begin` saved and closes the copy.
        #[cfg(unix)]
        unsafe {
            libc::dup2(self.saved_stdout, libc::STDOUT_FILENO);
            libc::close(self.saved_stdout);
        }
    }
}
